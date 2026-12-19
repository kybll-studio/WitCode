//! Credential access abstraction.
//!
//! Production wiring uses `witcode-storage`'s encrypted [`CredentialStore`];
//! tests can inject an in-memory implementation without touching the OS
//! keyring. Secret values never get logged or returned from channel methods
//! that do not explicitly need them.

use std::collections::BTreeMap;
use std::sync::Arc;

use std::sync::Mutex;
use uuid::Uuid;
use witcode_storage::credentials::{
    CredentialCipher, CredentialEnv, CredentialStore, SystemCredentialCipher,
    SystemCredentialCipherOptions, OAUTH_SESSION_REVISION_KEY,
};
use witcode_storage::paths::WitcodePaths;

use crate::error::{ServiceError, ServiceResult};

/// Minimal credential operations required by oauth, coding-plan and bots.
pub trait CredentialAccess: Send + Sync {
    fn load(&self, key: &str) -> ServiceResult<Option<String>>;
    fn save(&self, key: &str, value: &str) -> ServiceResult<()>;
    fn delete(&self, key: &str) -> ServiceResult<()>;
    fn load_many(&self, keys: &[&str]) -> ServiceResult<BTreeMap<String, Option<String>>>;
    /// Compare-and-set batch update. When `expected` is provided every key must
    /// currently hold the expected value (`None` = absent); returns `false`
    /// without applying changes when the precondition fails.
    fn update_many(
        &self,
        changes: &BTreeMap<String, Option<String>>,
        expected: Option<&BTreeMap<String, Option<String>>>,
    ) -> ServiceResult<bool>;
}

fn store_error(message: &str, error: impl std::fmt::Display) -> ServiceError {
    ServiceError::new(format!("Credential store error ({message}): {error}"))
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

pub fn create_credential_store(paths: &WitcodePaths) -> ServiceResult<CredentialStore> {
    let file_path = paths.credentials_file().map_err(|error| {
        ServiceError::new(format!("Unable to resolve credentials file: {error}"))
    })?;
    let env = CredentialEnv::from_witcode_env(paths.env());
    let options = SystemCredentialCipherOptions::new(file_path.clone(), env);
    let cipher: Arc<dyn CredentialCipher> = Arc::new(SystemCredentialCipher::new(options));
    Ok(CredentialStore::new(file_path, cipher))
}

pub fn create_store_access(paths: &WitcodePaths) -> ServiceResult<Arc<dyn CredentialAccess>> {
    Ok(Arc::new(StoreCredentialAccess::new(
        create_credential_store(paths)?,
    )))
}

impl CredentialAccess for StoreCredentialAccess {
    fn load(&self, key: &str) -> ServiceResult<Option<String>> {
        self.store
            .load(key)
            .map_err(|error| store_error(key, error))
    }

    fn save(&self, key: &str, value: &str) -> ServiceResult<()> {
        self.store
            .save(key, value)
            .map_err(|error| store_error(key, error))
    }

    fn delete(&self, key: &str) -> ServiceResult<()> {
        self.store
            .delete(key)
            .map_err(|error| store_error(key, error))
    }

    fn load_many(&self, keys: &[&str]) -> ServiceResult<BTreeMap<String, Option<String>>> {
        self.store
            .load_many(keys)
            .map_err(|error| store_error("loadMany", error))
    }

    fn update_many(
        &self,
        changes: &BTreeMap<String, Option<String>>,
        expected: Option<&BTreeMap<String, Option<String>>>,
    ) -> ServiceResult<bool> {
        self.store
            .update_many(changes, expected)
            .map_err(|error| store_error("updateMany", error))
    }
}

/// In-memory credential access, primarily for tests and ephemeral hosts.
#[derive(Debug, Default)]
pub struct MemoryCredentialAccess {
    values: Mutex<BTreeMap<String, String>>,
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
            values: Mutex::new(map),
        }
    }

    pub fn snapshot(&self) -> BTreeMap<String, String> {
        self.values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(key)
    }
}

impl CredentialAccess for MemoryCredentialAccess {
    fn load(&self, key: &str) -> ServiceResult<Option<String>> {
        Ok(self
            .values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned())
    }

    fn save(&self, key: &str, value: &str) -> ServiceResult<()> {
        self.values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    fn delete(&self, key: &str) -> ServiceResult<()> {
        self.values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        Ok(())
    }

    fn load_many(&self, keys: &[&str]) -> ServiceResult<BTreeMap<String, Option<String>>> {
        let values = self.values.lock().unwrap_or_else(|e| e.into_inner());
        let mut result = BTreeMap::new();
        for key in keys {
            result.insert((*key).to_owned(), values.get(*key).cloned());
        }
        Ok(result)
    }

    fn update_many(
        &self,
        changes: &BTreeMap<String, Option<String>>,
        expected: Option<&BTreeMap<String, Option<String>>>,
    ) -> ServiceResult<bool> {
        let mut values = self.values.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(expected) = expected {
            for (key, expected_value) in expected {
                if values.get(key) != expected_value.as_ref() {
                    return Ok(false);
                }
            }
        }
        let mut touched_auth = false;
        for (key, value) in changes {
            match value {
                None => {
                    values.remove(key);
                }
                Some(value) => {
                    values.insert(key.clone(), value.clone());
                }
            }
            if key == "witcodejwt" || key.starts_with("oauth:") {
                touched_auth = true;
            }
        }
        // Mirror the encrypted CredentialStore contract: oauth mutations always
        // rotate the session revision.
        if touched_auth && !changes.contains_key(OAUTH_SESSION_REVISION_KEY) {
            values.insert(
                OAUTH_SESSION_REVISION_KEY.to_owned(),
                Uuid::new_v4().to_string(),
            );
        }
        Ok(true)
    }
}
