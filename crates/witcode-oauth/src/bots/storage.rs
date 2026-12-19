//! Persistent bot configuration and conversation state repository.
//!
//! Mirrors upstream `repo.ts` / `storageMigration.ts`: primary
//! `bot-config.v3.json` & `bot-state.v3.json`, legacy import, file locks,
//! corruption fingerprints and recover-with-backup-verification.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value as Json};
use sha2::{Digest, Sha256};
use witcode_storage::atomic_file::{
    atomic_write_private_text_file, backup_corrupt_file, read_file_bytes, with_file_lock,
};
use witcode_storage::paths::WitcodePaths;

use crate::bots::types::{
    default_config, default_state, normalize_bot_config, normalize_command_policy,
    normalize_current_options, normalize_model_selection, BOTS_CONFIG_FILE,
    BOTS_LEGACY_CONFIG_FILE, BOTS_LEGACY_STATE_FILE, BOTS_STATE_FILE, BOTS_V2_STATE_FILE,
};
use crate::error::{ServiceError, ServiceResult};

#[derive(Debug, Clone)]
pub struct BotsStorageIssue {
    pub kind: String,
    pub filename: String,
    pub fingerprint: String,
}

impl BotsStorageIssue {
    pub fn to_json(&self) -> Json {
        json!({
            "kind": self.kind,
            "filename": self.filename,
            "fingerprint": self.fingerprint,
        })
    }
}

#[derive(Debug)]
enum RepoError {
    Corruption(BotsStorageIssue),
    Other(ServiceError),
}

impl From<ServiceError> for RepoError {
    fn from(value: ServiceError) -> Self {
        RepoError::Other(value)
    }
}

impl From<std::io::Error> for RepoError {
    fn from(value: std::io::Error) -> Self {
        RepoError::Other(value.into())
    }
}

impl From<witcode_storage::error::StorageError> for RepoError {
    fn from(value: witcode_storage::error::StorageError) -> Self {
        RepoError::Other(value.into())
    }
}

impl RepoError {
    fn into_service_error(self) -> ServiceError {
        match self {
            RepoError::Corruption(issue) => ServiceError::named(
                "BotStorageCorruptionError",
                format!(
                    "Bot {} data is corrupted ({}): {}",
                    issue.kind, issue.filename, issue.fingerprint
                ),
            )
            .with_data(issue.to_json()),
            RepoError::Other(error) => error,
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn parse_json_bytes(bytes: &[u8]) -> Result<Json, String> {
    serde_json::from_slice::<Json>(bytes).map_err(|error| error.to_string())
}

/// Strictly validates the v3 config shape.
fn validate_v3_config(value: &Json) -> Result<(), String> {
    let Some(object) = value.as_object() else {
        return Err("config root must be an object".to_owned());
    };
    if object.get("version").and_then(Json::as_i64) != Some(3) {
        return Err("config version must be 3".to_owned());
    }
    let Some(bots) = object.get("bots").and_then(Json::as_array) else {
        return Err("config bots must be an array".to_owned());
    };
    for bot in bots {
        let Some(entry) = bot.as_object() else {
            return Err("bot entry must be an object".to_owned());
        };
        if entry.get("id").and_then(Json::as_str).is_none()
            || entry.get("provider").and_then(Json::as_str).is_none()
            || entry.get("name").and_then(Json::as_str).is_none()
        {
            return Err("bot entry is missing required fields".to_owned());
        }
        if let Some(enabled) = entry.get("enabled") {
            if !enabled.is_boolean() {
                return Err("bot enabled must be a boolean".to_owned());
            }
        }
    }
    Ok(())
}

fn validate_v3_state(value: &Json) -> Result<(), String> {
    let Some(object) = value.as_object() else {
        return Err("state root must be an object".to_owned());
    };
    if object.get("version").and_then(Json::as_i64) != Some(3) {
        return Err("state version must be 3".to_owned());
    }
    let Some(bots) = object.get("bots").and_then(Json::as_object) else {
        return Err("state bots must be an object".to_owned());
    };
    for context in bots.values() {
        if !context.is_object() {
            return Err("state context must be an object".to_owned());
        }
    }
    Ok(())
}

fn config_path(dir: &Path, filename: &str) -> PathBuf {
    dir.join(filename)
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, RepoError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(RepoError::Other(error.into())),
    }
}

fn corruption_for(kind: &str, filename: &str, bytes: &[u8]) -> BotsStorageIssue {
    BotsStorageIssue {
        kind: kind.to_owned(),
        filename: filename.to_owned(),
        fingerprint: sha256_hex(bytes),
    }
}

fn write_pretty_file(path: &Path, value: &Json) -> Result<(), RepoError> {
    let mut text =
        serde_json::to_string_pretty(value).map_err(|error| RepoError::Other(error.into()))?;
    text.push('\n');
    atomic_write_private_text_file(path, &text)?;
    Ok(())
}

fn map_legacy_provider(provider: &str) -> String {
    match provider {
        "builtin:bigmodel" => "bigmodel-api".to_owned(),
        "builtin:zai" => "zai-api".to_owned(),
        "builtin:bigmodel-start-plan" => "account:bigmodel-start-plan".to_owned(),
        "builtin:zai-start-plan" => "account:zai-start-plan".to_owned(),
        "builtin:bigmodel-coding-plan" => "account:bigmodel-individual-coding-plan".to_owned(),
        "builtin:zai-coding-plan" => "account:zai-individual-coding-plan".to_owned(),
        "bigmodel" => "bigmodel-api".to_owned(),
        "zai" => "zai-api".to_owned(),
        "bigmodel-coding-plan" => "account:bigmodel-individual-coding-plan".to_owned(),
        "zai-coding-plan" => "account:zai-individual-coding-plan".to_owned(),
        "bigmodel-start-plan" => "account:bigmodel-start-plan".to_owned(),
        "zai-start-plan" => "account:zai-start-plan".to_owned(),
        other => other.to_owned(),
    }
}

fn migrate_legacy_selection(selection: &Json) -> Option<Json> {
    let object = selection.as_object()?;
    let provider_raw = object.get("providerId")?.as_str()?.trim();
    let model_raw = object.get("modelId")?.as_str()?.trim();
    if provider_raw.is_empty() || model_raw.is_empty() {
        return None;
    }
    if provider_raw.starts_with("builtin:") {
        let mapped = map_legacy_provider(provider_raw);
        if mapped.starts_with("builtin:") {
            return None;
        }
        let mut next = object.clone();
        next.insert("providerId".to_owned(), Json::String(mapped));
        return normalize_model_selection(&Json::Object(next));
    }
    normalize_model_selection(selection)
}

fn migrate_legacy_model_string(model: &str, thought_level: Option<&str>) -> Option<Json> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (provider_owned, model_owned) = if let Some(rest) = trimmed.strip_prefix("custom:") {
        let decoded = rest.replace("%2F", "/").replace("%3A", ":");
        match decoded.split_once('/') {
            Some((provider, model)) => (provider.to_owned(), model.to_owned()),
            None => return None,
        }
    } else {
        match trimmed.split_once('/') {
            Some((provider, model)) => (provider.to_owned(), model.to_owned()),
            None => ("bigmodel".to_owned(), trimmed.to_owned()),
        }
    };
    let provider_raw = provider_owned.as_str();
    let model_id = model_owned.as_str();
    let provider_id = map_legacy_provider(provider_raw.trim());
    let model_id = model_id.trim();
    if model_id.is_empty() || provider_id.is_empty() || provider_id.starts_with("builtin:") {
        return None;
    }
    let mut selection = Map::new();
    selection.insert("providerId".to_owned(), Json::String(provider_id));
    selection.insert("modelId".to_owned(), Json::String(model_id.to_owned()));
    if let Some(level) = thought_level
        .map(str::trim)
        .filter(|level| !level.is_empty())
    {
        selection.insert("options".to_owned(), json!({ "reasoningLevel": level }));
    }
    normalize_model_selection(&Json::Object(selection))
}

fn migrate_legacy_config(value: &Json) -> Result<Json, String> {
    let Some(object) = value.as_object() else {
        return Err("legacy config must be an object".to_owned());
    };
    let bots = object
        .get("bots")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    let mut migrated = Vec::with_capacity(bots.len());
    for bot in bots {
        let Some(entry) = bot.as_object() else {
            return Err("legacy bot must be an object".to_owned());
        };
        let mut next = entry.clone();
        let mut current = next
            .get("currentOptions")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        let existing_selection = current
            .get("modelSelection")
            .and_then(migrate_legacy_selection);
        let legacy_model = entry
            .get("model")
            .and_then(Json::as_str)
            .or_else(|| current.get("model").and_then(Json::as_str))
            .map(ToOwned::to_owned)
            .or_else(|| {
                entry
                    .get("currentOptions")
                    .and_then(|options| options.get("model"))
                    .and_then(Json::as_str)
                    .map(ToOwned::to_owned)
            });
        let legacy_thought = entry
            .get("thoughtLevel")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| {
                current
                    .get("thoughtLevel")
                    .and_then(Json::as_str)
                    .map(ToOwned::to_owned)
            });
        let selection = existing_selection.or_else(|| {
            legacy_model
                .as_deref()
                .and_then(|model| migrate_legacy_model_string(model, legacy_thought.as_deref()))
        });
        if let Some(selection) = selection {
            current.insert("modelSelection".to_owned(), selection);
        } else {
            current.remove("modelSelection");
        }
        for key in ["cli", "model", "thoughtLevel"] {
            current.remove(key);
        }
        next.insert(
            "currentOptions".to_owned(),
            normalize_current_options(Some(&Json::Object(current))),
        );
        next.remove("model");
        next.remove("thoughtLevel");
        if let Some(commands) = next.get("allowedCommands").cloned() {
            next.insert(
                "allowedCommands".to_owned(),
                normalize_command_policy(Some(&commands)),
            );
        }
        migrated.push(normalize_bot_config(&Json::Object(next)));
    }
    Ok(json!({ "version": 3, "bots": migrated }))
}

fn migrate_legacy_state(value: &Json) -> Result<Json, String> {
    let Some(object) = value.as_object() else {
        return Err("legacy state must be an object".to_owned());
    };
    let bots = if let Some(entries) = object.get("bots").and_then(Json::as_object) {
        entries.clone()
    } else if let Some(entries) = object.get("contexts").and_then(Json::as_object) {
        entries.clone()
    } else {
        Map::new()
    };
    let mut migrated = Map::new();
    for (key, context) in bots {
        let Some(entry) = context.as_object() else {
            return Err("legacy context must be an object".to_owned());
        };
        let mut next = entry.clone();
        if !next.contains_key("botId") {
            next.insert("botId".to_owned(), Json::String(key.clone()));
        }
        if let Some(draft) = entry.get("draftOptions").cloned() {
            let draft_object = if let Some(text) = draft.as_str() {
                let mut map = Map::new();
                map.insert("provider".to_owned(), Json::String("glm".to_owned()));
                map.insert("model".to_owned(), Json::String(text.to_owned()));
                map
            } else if let Some(object) = draft.as_object() {
                object.clone()
            } else {
                Map::new()
            };
            let mut normalized = Map::new();
            normalized.insert("provider".to_owned(), Json::String("glm".to_owned()));
            if let Some(selection) = draft_object
                .get("modelSelection")
                .and_then(migrate_legacy_selection)
                .or_else(|| {
                    draft_object
                        .get("model")
                        .and_then(Json::as_str)
                        .and_then(|model| migrate_legacy_model_string(model, None))
                })
            {
                normalized.insert("modelSelection".to_owned(), selection);
            }
            if let Some(mode) = draft_object.get("mode").and_then(Json::as_str) {
                if !mode.is_empty() {
                    normalized.insert("mode".to_owned(), Json::String(mode.to_owned()));
                }
            }
            next.insert("draftOptions".to_owned(), Json::Object(normalized));
        }
        if let Some(mode) = next.get("mode").and_then(Json::as_str) {
            if mode != "draft" && mode != "task" {
                next.insert("mode".to_owned(), Json::String("draft".to_owned()));
            }
        }
        migrated.insert(key, Json::Object(next));
    }
    Ok(json!({ "version": 3, "bots": migrated }))
}

pub struct BotsRepository {
    config_dir: PathBuf,
}

impl BotsRepository {
    pub fn new(paths: &WitcodePaths) -> Self {
        Self {
            config_dir: paths.app_config_dir(),
        }
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    fn primary_config_path(&self) -> PathBuf {
        config_path(&self.config_dir, BOTS_CONFIG_FILE)
    }

    fn primary_state_path(&self) -> PathBuf {
        config_path(&self.config_dir, BOTS_STATE_FILE)
    }

    fn read_config_unlocked(&self) -> Result<Json, RepoError> {
        let primary = self.primary_config_path();
        if let Some(bytes) = read_optional(&primary)? {
            let parsed = parse_json_bytes(&bytes).map_err(|_| {
                RepoError::Corruption(corruption_for("config", BOTS_CONFIG_FILE, &bytes))
            })?;
            validate_v3_config(&parsed).map_err(|_| {
                RepoError::Corruption(corruption_for("config", BOTS_CONFIG_FILE, &bytes))
            })?;
            return Ok(parsed);
        }
        let legacy_path = config_path(&self.config_dir, BOTS_LEGACY_CONFIG_FILE);
        if let Some(bytes) = read_optional(&legacy_path)? {
            let parsed = parse_json_bytes(&bytes).map_err(|_| {
                RepoError::Corruption(corruption_for("config", BOTS_LEGACY_CONFIG_FILE, &bytes))
            })?;
            let migrated = migrate_legacy_config(&parsed).map_err(|_| {
                RepoError::Corruption(corruption_for("config", BOTS_LEGACY_CONFIG_FILE, &bytes))
            })?;
            // Preserve the imported config as the v3 primary without touching the
            // legacy file (kept as rollback snapshot).
            write_pretty_file(&primary, &migrated)?;
            return Ok(migrated);
        }
        Ok(default_config())
    }

    fn write_config_unlocked(&self, config: &Json) -> Result<(), RepoError> {
        write_pretty_file(&self.primary_config_path(), config)
    }

    pub fn read_config(&self) -> ServiceResult<Json> {
        let primary = self.primary_config_path();
        let result: Result<Result<Json, RepoError>, witcode_storage::error::StorageError> =
            with_file_lock(&primary, || Ok(self.read_config_unlocked()));
        match result {
            Ok(inner) => inner.map_err(RepoError::into_service_error),
            Err(error) => Err(ServiceError::from(error)),
        }
    }

    pub fn write_config(&self, config: &Json) -> ServiceResult<()> {
        let primary = self.primary_config_path();
        let result: Result<Result<(), RepoError>, witcode_storage::error::StorageError> =
            with_file_lock(&primary, || Ok(self.write_config_unlocked(config)));
        match result {
            Ok(inner) => inner.map_err(RepoError::into_service_error),
            Err(error) => Err(ServiceError::from(error)),
        }
    }

    fn read_state_unlocked(&self) -> Result<Json, RepoError> {
        let primary = self.primary_state_path();
        if let Some(bytes) = read_optional(&primary)? {
            let parsed = parse_json_bytes(&bytes).map_err(|_| {
                RepoError::Corruption(corruption_for("state", BOTS_STATE_FILE, &bytes))
            })?;
            validate_v3_state(&parsed).map_err(|_| {
                RepoError::Corruption(corruption_for("state", BOTS_STATE_FILE, &bytes))
            })?;
            return Ok(parsed);
        }
        for (filename, is_v2) in [(BOTS_V2_STATE_FILE, true), (BOTS_LEGACY_STATE_FILE, false)] {
            let path = config_path(&self.config_dir, filename);
            if let Some(bytes) = read_optional(&path)? {
                let parsed = parse_json_bytes(&bytes).map_err(|_| {
                    RepoError::Corruption(corruption_for("state", filename, &bytes))
                })?;
                let migrated = if is_v2 {
                    let bots = parsed
                        .get("bots")
                        .and_then(Json::as_object)
                        .cloned()
                        .ok_or_else(|| {
                            RepoError::Corruption(corruption_for("state", filename, &bytes))
                        })?;
                    let mut valid = true;
                    for context in bots.values() {
                        if !context.is_object() {
                            valid = false;
                            break;
                        }
                    }
                    if !valid {
                        return Err(RepoError::Corruption(corruption_for(
                            "state", filename, &bytes,
                        )));
                    }
                    json!({ "version": 3, "bots": bots })
                } else {
                    migrate_legacy_state(&parsed).map_err(|_| {
                        RepoError::Corruption(corruption_for("state", filename, &bytes))
                    })?
                };
                write_pretty_file(&primary, &migrated)?;
                return Ok(migrated);
            }
        }
        Ok(default_state())
    }

    fn write_state_unlocked(&self, state: &Json) -> Result<(), RepoError> {
        write_pretty_file(&self.primary_state_path(), state)
    }

    pub fn read_state(&self) -> ServiceResult<Json> {
        let primary = self.primary_state_path();
        let result: Result<Result<Json, RepoError>, witcode_storage::error::StorageError> =
            with_file_lock(&primary, || Ok(self.read_state_unlocked()));
        match result {
            Ok(inner) => inner.map_err(RepoError::into_service_error),
            Err(error) => Err(ServiceError::from(error)),
        }
    }

    pub fn write_state(&self, state: &Json) -> ServiceResult<()> {
        let primary = self.primary_state_path();
        let result: Result<Result<(), RepoError>, witcode_storage::error::StorageError> =
            with_file_lock(&primary, || Ok(self.write_state_unlocked(state)));
        match result {
            Ok(inner) => inner.map_err(RepoError::into_service_error),
            Err(error) => Err(ServiceError::from(error)),
        }
    }

    /// Locked read-modify-write for one conversation context. Returning `None`
    /// removes the context from the state map.
    pub fn update_context<F>(&self, key: &str, update: F) -> ServiceResult<Option<Json>>
    where
        F: FnOnce(Option<Json>) -> Option<Json>,
    {
        let primary = self.primary_state_path();
        let result: Result<Result<Option<Json>, RepoError>, witcode_storage::error::StorageError> =
            with_file_lock(&primary, || Ok(self.update_context_unlocked(key, update)));
        match result {
            Ok(inner) => inner.map_err(RepoError::into_service_error),
            Err(error) => Err(ServiceError::from(error)),
        }
    }

    fn update_context_unlocked<F>(&self, key: &str, update: F) -> Result<Option<Json>, RepoError>
    where
        F: FnOnce(Option<Json>) -> Option<Json>,
    {
        let mut state = self.read_state_unlocked()?;
        let existing = state
            .get("bots")
            .and_then(Json::as_object)
            .and_then(|bots| bots.get(key))
            .cloned();
        let updated = update(existing);
        let bots = state
            .get_mut("bots")
            .and_then(Json::as_object_mut)
            .ok_or_else(|| RepoError::Other(ServiceError::new("Bot state storage is invalid.")))?;
        match &updated {
            Some(context) => {
                bots.insert(key.to_owned(), context.clone());
            }
            None => {
                bots.remove(key);
            }
        }
        self.write_state_unlocked(&state)?;
        Ok(updated)
    }

    fn checksum_file(&self, filename: &str) -> Result<(PathBuf, Vec<u8>), RepoError> {
        let safe_name = Path::new(filename)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if safe_name.is_empty() || safe_name != filename {
            return Err(RepoError::Other(ServiceError::new(
                "Bot data changed. Reload Bot settings before restoring.",
            )));
        }
        let path = config_path(&self.config_dir, safe_name);
        let bytes = read_file_bytes(&path).map_err(|_| {
            ServiceError::new("Bot data changed. Reload Bot settings before restoring.")
        })?;
        Ok((path, bytes))
    }

    /// Returns corruption issues for config and state files. Non-corruption
    /// IO errors surface as `Err`.
    pub fn get_storage_issues(&self) -> ServiceResult<Vec<Json>> {
        let mut issues = Vec::new();
        match self.read_config() {
            Ok(_) => {}
            Err(error) if error.name == "BotStorageCorruptionError" => {
                if let Some(data) = &error.data {
                    let data = crate::wire::value_to_json(data);
                    if data.is_object() {
                        issues.push(data);
                    }
                }
            }
            Err(error) => return Err(error),
        }
        match self.read_state() {
            Ok(_) => {}
            Err(error) if error.name == "BotStorageCorruptionError" => {
                if let Some(data) = &error.data {
                    let data = crate::wire::value_to_json(data);
                    if data.is_object() {
                        issues.push(data);
                    }
                }
            }
            Err(error) => return Err(error),
        }
        Ok(issues)
    }

    /// Validates and performs storage recovery: verify the corrupted files still
    /// match the reported fingerprint, back them up, verify backups, and write
    /// default primary files. Credentials are untouched.
    pub fn recover_storage(&self, requests: &[BotsStorageIssue]) -> ServiceResult<()> {
        let invalid = || ServiceError::new("Invalid Bot recovery request.");
        if requests.is_empty() || requests.len() > 2 {
            return Err(invalid());
        }
        let mut seen_kinds = std::collections::HashSet::new();
        for request in requests {
            if !matches!(request.kind.as_str(), "config" | "state")
                || request.filename.trim().is_empty()
                || request.fingerprint.trim().is_empty()
                || !seen_kinds.insert(request.kind.clone())
            {
                return Err(invalid());
            }
        }
        let config_target = self.primary_config_path();
        let result: Result<Result<(), RepoError>, witcode_storage::error::StorageError> =
            with_file_lock(&config_target, || {
                Ok(self.recover_storage_unlocked(requests))
            });
        match result {
            Ok(inner) => inner.map_err(RepoError::into_service_error),
            Err(error) => Err(ServiceError::from(error)),
        }
    }

    fn recover_storage_unlocked(&self, requests: &[BotsStorageIssue]) -> Result<(), RepoError> {
        let invalid = || ServiceError::new("Invalid Bot recovery request.");
        let mut verified: Vec<(PathBuf, String, String)> = Vec::new();
        for request in requests {
            let (path, bytes) = self
                .checksum_file(&request.filename)
                .map_err(|_| RepoError::Other(invalid()))?;
            if sha256_hex(&bytes) != request.fingerprint.to_lowercase() {
                return Err(RepoError::Other(ServiceError::new(
                    "Bot data changed. Reload Bot settings before restoring.",
                )));
            }
            verified.push((path, request.kind.clone(), request.fingerprint.clone()));
        }
        let state_target = self.primary_state_path();
        let result: Result<Result<(), RepoError>, witcode_storage::error::StorageError> =
            with_file_lock(&state_target, || Ok(self.recover_files_unlocked(&verified)));
        match result {
            Ok(inner) => inner,
            Err(error) => Err(RepoError::Other(error.into())),
        }
    }

    fn recover_files_unlocked(
        &self,
        verified: &[(PathBuf, String, String)],
    ) -> Result<(), RepoError> {
        for (path, _kind, fingerprint) in verified {
            let bytes = read_file_bytes(path).map_err(|_| {
                RepoError::Other(ServiceError::new(
                    "Bot data changed. Reload Bot settings before restoring.",
                ))
            })?;
            if sha256_hex(&bytes) != *fingerprint {
                return Err(RepoError::Other(ServiceError::new(
                    "Bot data changed. Reload Bot settings before restoring.",
                )));
            }
        }
        for (path, _kind, fingerprint) in verified {
            let backup = backup_corrupt_file(path).map_err(|_| {
                RepoError::Other(ServiceError::new(
                    "Bot backup verification failed. Original data was kept.",
                ))
            })?;
            let backup_bytes = read_file_bytes(&backup).map_err(|_| {
                RepoError::Other(ServiceError::new(
                    "Bot backup verification failed. Original data was kept.",
                ))
            })?;
            if sha256_hex(&backup_bytes) != *fingerprint {
                return Err(RepoError::Other(ServiceError::new(
                    "Bot backup verification failed. Original data was kept.",
                )));
            }
        }
        self.write_config_unlocked(&default_config())?;
        self.write_state_unlocked(&default_state())?;
        Ok(())
    }
}
