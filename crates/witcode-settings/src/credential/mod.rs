//! Native port of upstream `credentialService.ts` (Host-side encrypted
//! credential container) plus the upstream RPC scoping rules:
//!
//! - `inspectStore` / `recoverStore` are rejected with kind `feature_disabled`
//!   unless the service is explicitly configured for local Desktop recovery.
//! - `oauth:linked_bigmodel` is a Host-private credential and is rejected on the
//!   RPC surface (`load` / `save` / `delete`) with `Host private credential`.
//!
//! All encryption and keyring access go through `witcode-storage`'s
//! `SystemCredentialCipher`; the service itself never logs or echoes plaintext
//! credential values.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use witcode_rpc::Error;
use witcode_storage::atomic_file::{
    atomic_write_private_text_file, backup_corrupt_file, with_file_lock,
};
pub use witcode_storage::credentials::OAUTH_LINKED_BIGMODEL_KEY;
use witcode_storage::credentials::{
    assert_credential_generation, credential_generation, migrate_credential_record,
    parse_credential_record, read_raw_credential_record, read_raw_credential_record_locked,
    validate_credential_key, with_credential_file_mutation, with_credential_file_read,
    write_credential_record_locked, CredentialCipher, CredentialEnv, CredentialRecord, KeyCache,
    KeyringProvider, SystemCredentialCipher, SystemCredentialCipherOptions,
};
use witcode_storage::error::StorageError;
use witcode_storage::hex::encode as hex_encode;
use witcode_storage::paths::resolve_lexical_path;

use crate::error::{
    credential_storage_error, feature_disabled, path_string, storage_error, ServiceResult,
};

/// Host-private credential key rejected on the RPC surface.
pub use witcode_storage::credentials::OAUTH_LINKED_BIGMODEL_KEY as HOST_PRIVATE_CREDENTIAL_KEY;

const HOST_PRIVATE_CREDENTIAL_ERROR: &str = "Host private credential";
const RECOVERY_FEATURE_DISABLED_ERROR: &str =
    "Credential store recovery is only available from local Desktop";

/// Result of `inspectStore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum InspectStoreResult {
    Healthy,
    Corrupt { fingerprint: String },
}

/// Result of `recoverStore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum RecoverStoreResult {
    Changed,
    Recovered {
        #[serde(rename = "backupPath")]
        backup_path: String,
    },
}

/// Host-private `onDidMutate` operation kinds (upstream `LocalCredentialService`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CredentialMutationOperation {
    Save,
    Delete,
    Batch,
    Recover,
}

/// Payload of the Host-private `onDidMutate` credential event (never includes values).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CredentialMutationEvent {
    pub operation: CredentialMutationOperation,
    pub keys: Vec<String>,
}

/// Host-private mutation listener.
pub type CredentialMutationListener = Arc<dyn Fn(CredentialMutationEvent) + Send + Sync>;

/// Options for [`CredentialService`]. Supports injecting the cipher/keyring/env
/// and the local-desktop recovery policy.
pub struct CredentialServiceOptions {
    pub credentials_file: PathBuf,
    pub env: CredentialEnv,
    pub keyring: Option<Arc<dyn KeyringProvider>>,
    pub cache: Option<Arc<KeyCache>>,
    pub private_file_fallback: bool,
    /// Whether `inspectStore` / `recoverStore` are exposed on the RPC surface.
    /// Defaults to `false` (fail-closed; only the local Desktop enables it).
    pub local_desktop_recovery: bool,
    pub on_did_mutate: Option<CredentialMutationListener>,
    /// Optional fully injected cipher (used instead of constructing a
    /// `SystemCredentialCipher` from `env` / `keyring` / `cache`).
    pub cipher: Option<Arc<dyn CredentialCipher>>,
}

impl CredentialServiceOptions {
    pub fn new(credentials_file: impl Into<PathBuf>) -> Self {
        Self {
            credentials_file: credentials_file.into(),
            env: CredentialEnv::from_process(),
            keyring: None,
            cache: None,
            private_file_fallback: false,
            local_desktop_recovery: false,
            on_did_mutate: None,
            cipher: None,
        }
    }

    pub fn with_env(mut self, env: CredentialEnv) -> Self {
        self.env = env;
        self
    }

    pub fn with_keyring(mut self, keyring: Arc<dyn KeyringProvider>) -> Self {
        self.keyring = Some(keyring);
        self
    }

    pub fn with_cache(mut self, cache: Arc<KeyCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    pub fn with_private_file_fallback(mut self, enabled: bool) -> Self {
        self.private_file_fallback = enabled;
        self
    }

    pub fn with_local_desktop_recovery(mut self, enabled: bool) -> Self {
        self.local_desktop_recovery = enabled;
        self
    }

    pub fn with_on_did_mutate(mut self, listener: CredentialMutationListener) -> Self {
        self.on_did_mutate = Some(listener);
        self
    }

    pub fn with_cipher(mut self, cipher: Arc<dyn CredentialCipher>) -> Self {
        self.cipher = Some(cipher);
        self
    }
}

/// Native implementation of upstream `ICredentialService` / `LocalCredentialService`.
pub struct CredentialService {
    credentials_file: PathBuf,
    cipher: Arc<dyn CredentialCipher>,
    local_desktop_recovery: bool,
    on_did_mutate: Option<CredentialMutationListener>,
}

impl CredentialService {
    pub fn new(options: CredentialServiceOptions) -> Self {
        let credentials_file = resolve_lexical_path(&options.credentials_file);
        let cipher: Arc<dyn CredentialCipher> = match options.cipher {
            Some(cipher) => cipher,
            None => {
                let mut cipher_options =
                    SystemCredentialCipherOptions::new(credentials_file.clone(), options.env);
                cipher_options.keyring = options.keyring;
                cipher_options.cache = options.cache;
                cipher_options.private_file_fallback = options.private_file_fallback;
                Arc::new(SystemCredentialCipher::new(cipher_options))
            }
        };
        Self {
            credentials_file,
            cipher,
            local_desktop_recovery: options.local_desktop_recovery,
            on_did_mutate: options.on_did_mutate,
        }
    }

    pub fn credentials_file(&self) -> &Path {
        &self.credentials_file
    }

    pub fn local_desktop_recovery_enabled(&self) -> bool {
        self.local_desktop_recovery
    }

    pub fn on_did_mutate(&self, listener: CredentialMutationListener) {
        // Listeners are supplied through options; this helper is intentionally a
        // no-op for immutable construction. Present for API symmetry with the
        // setting event port.
        let _ = listener;
    }

    fn notify(&self, operation: CredentialMutationOperation, keys: Vec<String>) {
        if let Some(listener) = &self.on_did_mutate {
            listener(CredentialMutationEvent { operation, keys });
        }
    }

    // ── Internal record helpers ───────────────────────────────────────────────

    /// Equivalent to upstream `readCurrentLocked`: the caller already holds the
    /// credential file mutation lock; migrates legacy records and writes back.
    fn read_current_locked(&self) -> Result<CredentialRecord, StorageError> {
        let file = &self.credentials_file;
        let locked = read_raw_credential_record_locked(file)?;
        let migrated = migrate_credential_record(&locked, self.cipher.as_ref())?;
        match migrated {
            Some(next) => {
                write_credential_record_locked(file, &next)?;
                Ok(next)
            }
            None => Ok(locked),
        }
    }

    /// Equivalent to upstream `readCurrent`: unlocked read guarded by recovery
    /// generation checks; only enters the mutation lock when migration is needed.
    fn read_current(&self) -> Result<CredentialRecord, StorageError> {
        let file = &self.credentials_file;
        let current = with_credential_file_read(file, || read_raw_credential_record(file))?;
        if !current
            .values()
            .any(|value| self.cipher.needs_migration(value))
        {
            return Ok(current);
        }
        let generation = credential_generation(file)?;
        with_file_lock(file, || {
            assert_credential_generation(file, &generation)?;
            self.read_current_locked()
        })
    }

    // ── Host/core credential operations (not RPC-scoped) ──────────────────────

    pub fn load(&self, key: &str) -> ServiceResult<Option<String>> {
        let validated_key = validate_credential_key(key).map_err(credential_storage_error)?;
        let creds = self.read_current().map_err(credential_storage_error)?;
        let Some(raw_value) = creds.get(&validated_key) else {
            return Ok(None);
        };
        let plain = self.cipher.decrypt(raw_value).map_err(storage_error)?;
        Ok(Some(plain))
    }

    pub fn save(&self, key: &str, value: &str) -> ServiceResult<()> {
        let validated_key = validate_credential_key(key).map_err(credential_storage_error)?;
        // Upstream `credentialValueSchema` is `z.string()` (empty string allowed);
        // storage's CredentialStore rejects empty values, so encrypt directly here.
        let encrypted = self.cipher.encrypt(value).map_err(storage_error)?;
        let file = self.credentials_file.clone();
        let key_for_write = validated_key.clone();
        with_credential_file_mutation(&file, || {
            let mut creds = self.read_current_locked()?;
            creds.insert(key_for_write, encrypted);
            write_credential_record_locked(&file, &creds)
        })
        .map_err(credential_storage_error)?;
        self.notify(CredentialMutationOperation::Save, vec![validated_key]);
        Ok(())
    }

    pub fn delete(&self, key: &str) -> ServiceResult<()> {
        let validated_key = validate_credential_key(key).map_err(credential_storage_error)?;
        let file = self.credentials_file.clone();
        let key_for_write = validated_key.clone();
        with_credential_file_mutation(&file, || {
            let mut creds = self.read_current_locked()?;
            creds.remove(&key_for_write);
            write_credential_record_locked(&file, &creds)
        })
        .map_err(credential_storage_error)?;
        self.notify(CredentialMutationOperation::Delete, vec![validated_key]);
        Ok(())
    }

    /// `inspectStore`: read-only whole-container health check; never creates a
    /// backup and never treats decrypt failures as corruption.
    pub fn inspect_store(&self) -> ServiceResult<InspectStoreResult> {
        let file = self.credentials_file.clone();
        let result = with_credential_file_read(&file, || {
            let bytes = match fs::read(&file) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(InspectStoreResult::Healthy);
                }
                Err(error) => return Err(StorageError::io(&file, error)),
            };
            if parse_record_bytes(&bytes).is_ok() {
                Ok(InspectStoreResult::Healthy)
            } else {
                Ok(InspectStoreResult::Corrupt {
                    fingerprint: fingerprint_hex(&bytes),
                })
            }
        })
        .map_err(credential_storage_error)?;
        Ok(result)
    }

    /// `recoverStore`: under the credential file lock, verifies the corrupt
    /// fingerprint, backs up the raw bytes (verified), advances the recovery
    /// generation, and resets the container to an empty record.
    pub fn recover_store(&self, expected: &str) -> ServiceResult<RecoverStoreResult> {
        if !is_valid_fingerprint(expected) {
            return Err(Error::new("Invalid credential recovery fingerprint"));
        }
        let file = self.credentials_file.clone();
        let mut message_failure: Option<RecoverFailure> = None;
        let outcome = with_file_lock(&file, || match recover_store_locked(&file, expected) {
            Ok(value) => Ok(Some(value)),
            Err(RecoverFailure::Storage(error)) => Err(error),
            Err(RecoverFailure::Message(message)) => {
                message_failure = Some(RecoverFailure::Message(message));
                Ok(None)
            }
        });
        let result = match outcome {
            Ok(Some(value)) => value,
            Ok(None) => {
                return Err(message_failure
                    .take()
                    .unwrap_or_else(|| {
                        RecoverFailure::Message("Credential recovery failed".to_string())
                    })
                    .into_rpc_error());
            }
            Err(error) => return Err(credential_storage_error(error)),
        };
        if matches!(result, RecoverStoreResult::Recovered { .. }) {
            self.notify(CredentialMutationOperation::Recover, Vec::new());
        }
        Ok(result)
    }

    // ── RPC-scoped surface (upstream credential RPC wrapper + recovery scoping) ─

    fn guard_host_private_key(key: &str) -> ServiceResult<()> {
        if key == OAUTH_LINKED_BIGMODEL_KEY || key.trim() == OAUTH_LINKED_BIGMODEL_KEY {
            return Err(Error::new(HOST_PRIVATE_CREDENTIAL_ERROR));
        }
        Ok(())
    }

    pub fn rpc_load(&self, key: &str) -> ServiceResult<Option<String>> {
        Self::guard_host_private_key(key)?;
        self.load(key)
    }

    pub fn rpc_save(&self, key: &str, value: &str) -> ServiceResult<()> {
        Self::guard_host_private_key(key)?;
        self.save(key, value)
    }

    pub fn rpc_delete(&self, key: &str) -> ServiceResult<()> {
        Self::guard_host_private_key(key)?;
        self.delete(key)
    }

    pub fn rpc_inspect_store(&self) -> ServiceResult<InspectStoreResult> {
        if !self.local_desktop_recovery {
            return Err(feature_disabled(RECOVERY_FEATURE_DISABLED_ERROR));
        }
        self.inspect_store()
    }

    pub fn rpc_recover_store(&self, expected: &str) -> ServiceResult<RecoverStoreResult> {
        if !self.local_desktop_recovery {
            return Err(feature_disabled(RECOVERY_FEATURE_DISABLED_ERROR));
        }
        self.recover_store(expected)
    }
}

fn fingerprint_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex_encode(&digest)
}

fn is_valid_fingerprint(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn parse_record_bytes(bytes: &[u8]) -> Result<CredentialRecord, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    let value: serde_json::Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    parse_credential_record(value).map_err(|error| error.to_string())
}

enum RecoverFailure {
    Storage(StorageError),
    Message(String),
}

impl From<StorageError> for RecoverFailure {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl RecoverFailure {
    fn into_rpc_error(self) -> Error {
        match self {
            Self::Storage(error) => credential_storage_error(error),
            Self::Message(message) => Error::new(message),
        }
    }
}

fn recover_backup_path(file: &Path, fingerprint: &str) -> PathBuf {
    let mut os = file.as_os_str().to_os_string();
    os.push(format!(
        ".corrupt-{}.{}.bak",
        &fingerprint[..24],
        Uuid::new_v4()
    ));
    PathBuf::from(os)
}

fn write_new_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    Ok(())
}

fn recover_store_locked(file: &Path, expected: &str) -> Result<RecoverStoreResult, RecoverFailure> {
    let raw = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RecoverStoreResult::Changed);
        }
        Err(error) => return Err(StorageError::io(file, error).into()),
    };
    if fingerprint_hex(&raw) != expected || parse_record_bytes(&raw).is_ok() {
        return Ok(RecoverStoreResult::Changed);
    }

    let mut backup_path = backup_corrupt_file(file)?;
    let backup_matches = fs::read(&backup_path)
        .map(|backup| backup == raw)
        .unwrap_or(false);
    if !backup_matches {
        // A previous interrupted backup may be incomplete; never overwrite that
        // evidence and never block confirmed recovery on it.
        backup_path = recover_backup_path(file, expected);
        write_new_private_file(&backup_path, &raw)
            .map_err(|error| RecoverFailure::Message(error.to_string()))?;
        let verified = fs::read(&backup_path)
            .map(|backup| backup == raw)
            .unwrap_or(false);
        if !verified {
            return Err(RecoverFailure::Message(
                "Credential backup verification failed".to_string(),
            ));
        }
    }

    // Persist the new generation first so stale cross-process reads/Writes are
    // rejected; if the reset write fails the raw corrupt file is still present.
    let generation = Uuid::new_v4().to_string();
    let generation_path = generation_file_path(file);
    atomic_write_private_text_file(&generation_path, &generation)?;
    atomic_write_private_text_file(file, "{}\n")?;
    tracing::info!(
        target: "witcode_settings::credential",
        "corrupt credential store recovered after confirmation (backup: {})",
        backup_path.display()
    );
    Ok(RecoverStoreResult::Recovered {
        backup_path: path_string(&backup_path),
    })
}

fn generation_file_path(file: &Path) -> PathBuf {
    let mut os = file.as_os_str().to_os_string();
    os.push(".recovery-generation");
    PathBuf::from(os)
}

/// Re-export of the credential record type for Host callers.
pub type StoredCredentialRecord = BTreeMap<String, String>;
