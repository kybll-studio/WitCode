//! Credential access abstraction.
//!
//! Production wiring uses `witcode-storage`'s encrypted [`CredentialStore`]; tests
//! can inject an in-memory implementation without touching the OS keyring.

use std::sync::Arc;

use witcode_storage::credentials::{
    CredentialCipher, CredentialEnv, CredentialStore, SystemCredentialCipher,
    SystemCredentialCipherOptions,
};
use witcode_storage::paths::WitcodePaths;

use crate::error::{ServiceError, ServiceResult};

/// Minimal credential operations required by feedback, client-config and
/// usage-stats. Mirrors the upstream `LocalCredentialService` subset.
pub trait CredentialAccess: Send + Sync {
    fn load(&self, key: &str) -> ServiceResult<Option<String>>;
    fn save(&self, key: &str, value: &str) -> ServiceResult<()>;
    fn delete(&self, key: &str) -> ServiceResult<()>;
    /// Saves `value` only when the key is currently absent; returns the value
    /// that ends up stored (the existing one when another writer won the race).
    fn save_if_absent(&self, key: &str, value: &str) -> ServiceResult<String>;
    /// Deletes the key only when its current value equals `expected`.
    fn delete_if_value(&self, key: &str, expected: &str) -> ServiceResult<bool>;
}

/// `CredentialAccess` backed by the encrypted credential store.
pub struct StoreCredentialAccess {
    store: CredentialStore,
}

impl StoreCredentialAccess {
    pub fn new(store: CredentialStore) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &CredentialStore {
        &self.store
    }
}

pub fn create_store(paths: &WitcodePaths) -> ServiceResult<CredentialStore> {
    let file_path = paths.credentials_file().map_err(|error| {
        ServiceError::new(format!("Unable to resolve credentials file: {error}"))
    })?;
    let env = CredentialEnv::from_witcode_env(paths.env());
    let options = SystemCredentialCipherOptions::new(file_path.clone(), env);
    let cipher: Arc<dyn CredentialCipher> = Arc::new(SystemCredentialCipher::new(options));
    Ok(CredentialStore::new(file_path, cipher))
}

impl CredentialAccess for StoreCredentialAccess {
    fn load(&self, key: &str) -> ServiceResult<Option<String>> {
        self.store
            .load(key)
            .map_err(|error| ServiceError::new(format!("Credential store error: {error}")))
    }

    fn save(&self, key: &str, value: &str) -> ServiceResult<()> {
        self.store
            .save(key, value)
            .map_err(|error| ServiceError::new(format!("Credential store error: {error}")))
    }

    fn delete(&self, key: &str) -> ServiceResult<()> {
        self.store
            .delete(key)
            .map_err(|error| ServiceError::new(format!("Credential store error: {error}")))
    }

    fn save_if_absent(&self, key: &str, value: &str) -> ServiceResult<String> {
        use std::collections::BTreeMap;
        let mut changes = BTreeMap::new();
        changes.insert(key.to_owned(), Some(value.to_owned()));
        let mut expected = BTreeMap::new();
        expected.insert(key.to_owned(), None);
        let committed = self
            .store
            .update_many(&changes, Some(&expected))
            .map_err(|error| ServiceError::new(format!("Credential store error: {error}")))?;
        if committed {
            Ok(value.to_owned())
        } else {
            Ok(self.load(key)?.unwrap_or_else(|| value.to_owned()))
        }
    }

    fn delete_if_value(&self, key: &str, expected: &str) -> ServiceResult<bool> {
        self.store
            .delete_if_value(key, expected)
            .map_err(|error| ServiceError::new(format!("Credential store error: {error}")))
    }
}

/// In-memory credential access, primarily for tests and ephemeral hosts.
#[derive(Debug, Default)]
pub struct MemoryCredentialAccess {
    values: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
}

impl MemoryCredentialAccess {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_values<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let map = pairs
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect();
        Self {
            values: std::sync::Mutex::new(map),
        }
    }

    pub fn snapshot(&self) -> std::collections::BTreeMap<String, String> {
        self.values
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl CredentialAccess for MemoryCredentialAccess {
    fn load(&self, key: &str) -> ServiceResult<Option<String>> {
        Ok(self
            .values
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(key)
            .cloned())
    }

    fn save(&self, key: &str, value: &str) -> ServiceResult<()> {
        self.values
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    fn delete(&self, key: &str) -> ServiceResult<()> {
        self.values
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(key);
        Ok(())
    }

    fn save_if_absent(&self, key: &str, value: &str) -> ServiceResult<String> {
        let mut map = self
            .values
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(map
            .entry(key.to_owned())
            .or_insert_with(|| value.to_owned())
            .clone())
    }

    fn delete_if_value(&self, key: &str, expected: &str) -> ServiceResult<bool> {
        let mut map = self
            .values
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if map.get(key).map(String::as_str) == Some(expected) {
            map.remove(key);
            Ok(true)
        } else {
            Ok(false)
        }
    }
}
