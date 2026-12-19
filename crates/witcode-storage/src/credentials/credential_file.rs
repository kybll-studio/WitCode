use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use uuid::Uuid;

use crate::atomic_file::{atomic_write_private_text_file, backup_corrupt_file, with_file_lock};
use crate::error::{Result, StorageError};
use crate::paths::resolve_lexical_path;

use super::system_cipher::{
    appended_suffix, migrate_credential_record, write_credential_record_locked, CredentialCipher,
};

pub const OAUTH_SESSION_REVISION_KEY: &str = "oauth:session_revision";
pub const OAUTH_LINKED_BIGMODEL_KEY: &str = "oauth:linked_bigmodel";
pub const WRITE_PROBE_VALUE: &str = "witcode-credential-write-probe";

/// Plaintext-keyed credential container; JSON object with string values.
pub type CredentialRecord = BTreeMap<String, String>;

pub fn parse_credential_record(value: Value) -> Result<CredentialRecord> {
    let Value::Object(map) = value else {
        return Err(StorageError::InvalidCredentialRecord {
            message: "Credential record must be an object".to_string(),
        });
    };
    let mut record = CredentialRecord::new();
    for (key, entry) in map {
        let Value::String(text) = entry else {
            return Err(StorageError::InvalidCredentialRecord {
                message: format!("Credential record value must be a string: {key}"),
            });
        };
        record.insert(key, text);
    }
    Ok(record)
}

pub fn validate_credential_key(key: &str) -> Result<String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(StorageError::EmptyCredentialKey);
    }
    Ok(trimmed.to_string())
}

pub fn validate_credential_value(value: &str) -> Result<String> {
    if value.is_empty() {
        return Err(StorageError::EmptyCredentialValue);
    }
    Ok(value.to_string())
}

fn generation_path(file_path: &Path) -> PathBuf {
    appended_suffix(&resolve_lexical_path(file_path), ".recovery-generation")
}

/// Current recovery generation; empty string when the generation file does not exist.
pub fn credential_generation(file_path: &Path) -> Result<String> {
    let path = generation_path(file_path);
    match fs::read(&path) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(StorageError::io(&path, error)),
    }
}

pub fn assert_credential_generation(file_path: &Path, expected: &str) -> Result<()> {
    if credential_generation(file_path)? != expected {
        return Err(StorageError::CredentialStoreChanged);
    }
    Ok(())
}

/// Advance the recovery generation (separate file from the credential container).
pub fn advance_credential_generation(file_path: &Path) -> Result<String> {
    let generation = Uuid::new_v4().to_string();
    let path = generation_path(file_path);
    atomic_write_private_text_file(&path, &generation)?;
    Ok(generation)
}

/// Strict read (fatal UTF-8, JSON object of strings). Corrupt files are backed up first.
pub fn read_raw_credential_record(file_path: &Path) -> Result<CredentialRecord> {
    let resolved = resolve_lexical_path(file_path);
    let bytes = match fs::read(&resolved) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CredentialRecord::new())
        }
        Err(error) => return Err(StorageError::io(&resolved, error)),
    };
    let parsed = (|| -> Result<CredentialRecord> {
        let text =
            std::str::from_utf8(&bytes).map_err(|error| StorageError::InvalidCredentialRecord {
                message: format!("invalid UTF-8: {error}"),
            })?;
        let value: Value =
            serde_json::from_str(text).map_err(|error| StorageError::InvalidCredentialRecord {
                message: error.to_string(),
            })?;
        parse_credential_record(value)
    })();
    match parsed {
        Ok(record) => Ok(record),
        Err(_) => {
            let backup_path = backup_corrupt_file(&resolved).ok();
            Err(StorageError::CorruptCredentialRecord {
                path: resolved,
                backup_path,
            })
        }
    }
}

/// Caller already holds the credential file lock.
pub fn read_raw_credential_record_locked(file_path: &Path) -> Result<CredentialRecord> {
    read_raw_credential_record(file_path)
}

/// Read with before/after recovery-generation checks.
pub fn with_credential_file_read<T, F>(file_path: &Path, read: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    let generation = credential_generation(file_path)?;
    let result = read();
    assert_credential_generation(file_path, &generation)?;
    result
}

/// Acquire the upstream file lock, verify the captured generation, then run `mutate`.
pub fn with_credential_file_mutation<T, F>(file_path: &Path, mutate: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    let resolved = resolve_lexical_path(file_path);
    let generation = credential_generation(&resolved)?;
    with_file_lock(&resolved, || {
        assert_credential_generation(&resolved, &generation)?;
        mutate()
    })
}

#[derive(Clone)]
pub struct CredentialStore {
    file_path: PathBuf,
    cipher: Arc<dyn CredentialCipher>,
}

impl std::fmt::Debug for CredentialStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialStore")
            .field("file_path", &self.file_path)
            .finish()
    }
}

impl CredentialStore {
    pub fn new(file_path: impl Into<PathBuf>, cipher: Arc<dyn CredentialCipher>) -> Self {
        let file_path = resolve_lexical_path(&file_path.into());
        Self { file_path, cipher }
    }

    pub fn file_path(&self) -> &Path {
        &self.file_path
    }

    /// Confirm the store is writable using the same key path as first write, without persisting.
    pub fn assert_writable(&self) -> Result<()> {
        self.cipher.encrypt(WRITE_PROBE_VALUE).map(|_| ())
    }

    fn read_current(&self) -> Result<CredentialRecord> {
        let first = with_credential_file_read(&self.file_path, || {
            read_raw_credential_record(&self.file_path)
        })?;
        if !first
            .values()
            .any(|value| self.cipher.needs_migration(value))
        {
            return Ok(first);
        }
        let generation = credential_generation(&self.file_path)?;
        with_file_lock(&self.file_path, || {
            assert_credential_generation(&self.file_path, &generation)?;
            let locked = read_raw_credential_record_locked(&self.file_path)?;
            let migrated = migrate_credential_record(&locked, self.cipher.as_ref())?;
            if let Some(next) = &migrated {
                write_credential_record_locked(&self.file_path, next)?;
                return Ok(next.clone());
            }
            Ok(locked)
        })
    }

    fn commit_with_generation<F>(&self, generation: &str, mutation: F) -> Result<bool>
    where
        F: FnOnce(&mut CredentialRecord) -> Result<bool>,
    {
        with_file_lock(&self.file_path, || {
            assert_credential_generation(&self.file_path, generation)?;
            let mut raw = read_raw_credential_record_locked(&self.file_path)?;
            if let Some(next) = migrate_credential_record(&raw, self.cipher.as_ref())? {
                raw = next;
            }
            if !mutation(&mut raw)? {
                return Ok(false);
            }
            write_credential_record_locked(&self.file_path, &raw)?;
            Ok(true)
        })
    }

    pub fn load(&self, key: &str) -> Result<Option<String>> {
        let key = validate_credential_key(key)?;
        let raw = self.read_current()?;
        match raw.get(&key) {
            None => Ok(None),
            Some(encrypted) => Ok(Some(self.cipher.decrypt(encrypted)?)),
        }
    }

    pub fn load_many(&self, keys: &[&str]) -> Result<BTreeMap<String, Option<String>>> {
        let raw = self.read_current()?;
        let mut result = BTreeMap::new();
        for key in keys {
            let validated = validate_credential_key(key)?;
            let value = match raw.get(&validated) {
                None => None,
                Some(encrypted) => Some(self.cipher.decrypt(encrypted)?),
            };
            result.insert((*key).to_string(), value);
        }
        Ok(result)
    }

    pub fn update_many(
        &self,
        changes: &BTreeMap<String, Option<String>>,
        expected: Option<&BTreeMap<String, Option<String>>>,
    ) -> Result<bool> {
        let generation = credential_generation(&self.file_path)?;
        let mut entries: Vec<(String, Option<String>)> = Vec::with_capacity(changes.len());
        for (key, value) in changes {
            let validated_key = validate_credential_key(key)?;
            let encrypted = match value {
                None => None,
                Some(plain) => Some(self.cipher.encrypt(&validate_credential_value(plain)?)?),
            };
            entries.push((validated_key, encrypted));
        }
        let mut expected_entries: Vec<(String, Option<String>)> = Vec::new();
        if let Some(expected) = expected {
            for (key, value) in expected {
                let validated_key = validate_credential_key(key)?;
                let validated_value = match value {
                    None => None,
                    Some(plain) => Some(validate_credential_value(plain)?),
                };
                expected_entries.push((validated_key, validated_value));
            }
        }
        self.commit_with_generation(&generation, |raw| {
            for (key, expected_plain) in &expected_entries {
                let current = match raw.get(key) {
                    None => None,
                    Some(encrypted) => Some(self.cipher.decrypt(encrypted)?),
                };
                if current != *expected_plain {
                    return Ok(false);
                }
            }
            let mut touched_auth = false;
            for (key, encrypted) in &entries {
                match encrypted {
                    None => {
                        raw.remove(key);
                    }
                    Some(value) => {
                        raw.insert(key.clone(), value.clone());
                    }
                }
                if key == "witcodejwt" || key.starts_with("oauth:") {
                    touched_auth = true;
                }
            }
            if touched_auth {
                raw.insert(
                    OAUTH_SESSION_REVISION_KEY.to_string(),
                    self.cipher.encrypt(&Uuid::new_v4().to_string())?,
                );
            }
            Ok(true)
        })
    }

    pub fn save(&self, key: &str, value: &str) -> Result<()> {
        let mut changes = BTreeMap::new();
        changes.insert(key.to_string(), Some(value.to_string()));
        let committed = self.update_many(&changes, None)?;
        debug_assert!(committed);
        Ok(())
    }

    pub fn save_many(&self, entries: &BTreeMap<String, String>) -> Result<()> {
        let changes = entries
            .iter()
            .map(|(key, value)| (key.clone(), Some(value.clone())))
            .collect::<BTreeMap<_, _>>();
        let committed = self.update_many(&changes, None)?;
        debug_assert!(committed);
        Ok(())
    }

    pub fn save_replacing(&self, key: &str, value: &str, replaced_keys: &[&str]) -> Result<()> {
        let validated_key = validate_credential_key(key)?;
        let validated_value = validate_credential_value(value)?;
        let mut replaced = Vec::with_capacity(replaced_keys.len());
        for replaced_key in replaced_keys {
            replaced.push(validate_credential_key(replaced_key)?);
        }
        let generation = credential_generation(&self.file_path)?;
        let encrypted = self.cipher.encrypt(&validated_value)?;
        let committed = self.commit_with_generation(&generation, |raw| {
            raw.insert(validated_key.clone(), encrypted.clone());
            for replaced_key in &replaced {
                if replaced_key != &validated_key {
                    raw.remove(replaced_key);
                }
            }
            Ok(true)
        })?;
        debug_assert!(committed);
        Ok(())
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        let validated_key = validate_credential_key(key)?;
        let generation = credential_generation(&self.file_path)?;
        let committed = self.commit_with_generation(&generation, |raw| {
            raw.remove(&validated_key);
            Ok(true)
        })?;
        debug_assert!(committed);
        Ok(())
    }

    pub fn delete_if_value(&self, key: &str, expected_value: &str) -> Result<bool> {
        let validated_key = validate_credential_key(key)?;
        let validated_expected = validate_credential_value(expected_value)?;
        let generation = credential_generation(&self.file_path)?;
        let mut deleted = false;
        self.commit_with_generation(&generation, |raw| {
            let Some(encrypted) = raw.get(&validated_key) else {
                return Ok(true);
            };
            if self.cipher.decrypt(encrypted)? != validated_expected {
                return Ok(true);
            }
            raw.remove(&validated_key);
            deleted = true;
            Ok(true)
        })?;
        Ok(deleted)
    }

    pub fn delete_many_if_value(
        &self,
        guard_key: &str,
        expected_guard_value: &str,
        keys_to_delete: &[&str],
    ) -> Result<bool> {
        let validated_guard = validate_credential_key(guard_key)?;
        let validated_expected = validate_credential_value(expected_guard_value)?;
        let mut validated_keys = Vec::with_capacity(keys_to_delete.len());
        for key in keys_to_delete {
            validated_keys.push(validate_credential_key(key)?);
        }
        let generation = credential_generation(&self.file_path)?;
        let mut deleted = false;
        self.commit_with_generation(&generation, |raw| {
            let Some(encrypted) = raw.get(&validated_guard) else {
                return Ok(true);
            };
            if self.cipher.decrypt(encrypted)? != validated_expected {
                return Ok(true);
            }
            for key in &validated_keys {
                raw.remove(key);
            }
            deleted = true;
            Ok(true)
        })?;
        Ok(deleted)
    }
}
