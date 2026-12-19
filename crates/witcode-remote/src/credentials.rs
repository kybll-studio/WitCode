//! Credential access abstraction for connection profiles and remote server tokens.
//!
//! Production wiring uses `witcode-storage`'s encrypted [`CredentialStore`];
//! tests inject [`MemoryCredentialAccess`] so no OS keyring or real credential
//! file is touched.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use witcode_storage::credentials::{
    CredentialCipher, CredentialEnv, CredentialStore, SystemCredentialCipher,
    SystemCredentialCipherOptions,
};
use witcode_storage::paths::WitcodePaths;

use crate::error::{ServiceError, ServiceResult};

pub trait CredentialAccess: Send + Sync {
    fn load(&self, key: &str) -> ServiceResult<Option<String>>;
    fn save(&self, key: &str, value: &str) -> ServiceResult<()>;
    fn delete(&self, key: &str) -> ServiceResult<()>;
}

/// `CredentialAccess` backed by `witcode-storage`'s encrypted credential store.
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

pub fn create_store_access(paths: &WitcodePaths) -> ServiceResult<Arc<dyn CredentialAccess>> {
    Ok(Arc::new(StoreCredentialAccess::new(create_store(paths)?)))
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
}

/// In-memory credential access for tests and ephemeral hosts.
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
        let values = pairs
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect();
        Self {
            values: Mutex::new(values),
        }
    }

    pub fn snapshot(&self) -> BTreeMap<String, String> {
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
}

/// Reads a credential, treating undecryptable/unavailable values as absent
/// (upstream `loadUsableCredential` semantics). Other IO failures on the
/// production store surface as absent with a warning so a single bad profile
/// cannot block the whole source directory.
pub fn load_usable(credentials: &dyn CredentialAccess, key: &str) -> Option<String> {
    match credentials.load(key) {
        Ok(value) => value.filter(|value| !value.is_empty()),
        Err(error) => {
            tracing::warn!(
                key = %redact_key(key),
                "Source directory skipped an unavailable credential: {}",
                error.message
            );
            None
        }
    }
}

fn redact_key(key: &str) -> String {
    // Credential keys carry profile ids; never print the full key.
    match key.split_once(':') {
        Some((prefix, _)) => format!("{prefix}:[redacted]"),
        None => "[redacted]".to_owned(),
    }
}
