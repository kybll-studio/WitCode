use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::atomic_file::{atomic_write_private_text_file, with_file_lock};
use crate::error::{
    CredentialKeyFailureDiagnostic, CredentialKeyFailureStage, Result, StorageError,
};
use crate::paths::{resolve_lexical_path, WitcodeEnv};

use super::credential_file::{credential_generation, CredentialRecord};
use super::format::{
    decode_encoded_key, decrypt_error, digest_bytes, encode_key, encoded_key_fingerprint,
    generate_encoded_key, is_encoded_key, is_key_fingerprint, key_fingerprint, open, seal,
    ZeroizeKey, CREDENTIAL_SECRET_FILE, CREDENTIAL_SOURCE_FILE, ENV_CIPHERTEXT_PREFIX,
    LEGACY_PREFIX, OS_CIPHERTEXT_PREFIX, OS_SOURCE_MARKER, SYSTEM_PREFIX, SYSTEM_SERVICE,
};
use super::keyring::{KeyringProvider, SecretStoreError, SystemKeyring};
use super::legacy::{legacy_key_candidates_for, LegacyCredentialCipher, LegacyKeyContext};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    Os,
    Env,
}

impl KeySource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Os => "os",
            Self::Env => "env",
        }
    }
}

#[derive(Clone)]
struct KeyMaterial {
    key: ZeroizeKey,
    source: KeySource,
    legacy_secret: Option<Zeroizing<String>>,
    generation: String,
}

impl std::fmt::Debug for KeyMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyMaterial")
            .field("source", &self.source)
            .field("has_legacy_secret", &self.legacy_secret.is_some())
            .field("generation_present", &!self.generation.is_empty())
            .finish()
    }
}

#[derive(Clone, Debug)]
enum CachedError {
    Unavailable {
        diagnostic: Option<CredentialKeyFailureDiagnostic>,
        detail: String,
    },
    LockTimeout {
        file_path: PathBuf,
        lock_path: PathBuf,
        waited_ms: u64,
    },
}

impl CachedError {
    fn from_error(error: &StorageError) -> Option<Self> {
        match error {
            StorageError::SecureStorageUnavailable { diagnostic, detail } => {
                Some(Self::Unavailable {
                    diagnostic: diagnostic.clone(),
                    detail: detail.clone(),
                })
            }
            StorageError::LockTimeout {
                file_path,
                lock_path,
                waited_ms,
            } => Some(Self::LockTimeout {
                file_path: file_path.clone(),
                lock_path: lock_path.clone(),
                waited_ms: *waited_ms,
            }),
            _ => None,
        }
    }

    fn into_error(self) -> StorageError {
        match self {
            Self::Unavailable { diagnostic, detail } => {
                StorageError::SecureStorageUnavailable { diagnostic, detail }
            }
            Self::LockTimeout {
                file_path,
                lock_path,
                waited_ms,
            } => StorageError::LockTimeout {
                file_path,
                lock_path,
                waited_ms,
            },
        }
    }
}

#[derive(Clone)]
enum CachedOutcome {
    Success(KeyMaterial),
    Failure { id: u64, error: CachedError },
}

impl std::fmt::Debug for CachedOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Success(material) => f.debug_tuple("Success").field(material).finish(),
            Self::Failure { id, error } => f
                .debug_struct("Failure")
                .field("id", id)
                .field("error", error)
                .finish(),
        }
    }
}

static NEXT_FAILURE_ID: AtomicU64 = AtomicU64::new(1);

/// Process-scoped key material cache (success and failure outcomes, keyed by resolved file path).
#[derive(Debug, Default)]
pub struct KeyCache {
    entries: Mutex<HashMap<PathBuf, CachedOutcome>>,
}

impl KeyCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    pub fn remove(&self, file_path: &Path) {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&resolve_lexical_path(file_path));
    }

    fn get(&self, file_path: &Path) -> Option<CachedOutcome> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(file_path)
            .cloned()
    }

    fn insert_success(&self, file_path: PathBuf, material: KeyMaterial) {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(file_path, CachedOutcome::Success(material));
    }

    fn insert_failure(&self, file_path: PathBuf, error: CachedError) -> u64 {
        let id = NEXT_FAILURE_ID.fetch_add(1, Ordering::SeqCst);
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(file_path, CachedOutcome::Failure { id, error });
        id
    }

    fn matches_failure(&self, file_path: &Path, id: u64) -> bool {
        matches!(
            self.get(file_path),
            Some(CachedOutcome::Failure { id: cached, .. }) if cached == id
        )
    }

    pub fn cached_failure_id(&self, file_path: &Path) -> Option<u64> {
        match self.get(&resolve_lexical_path(file_path)) {
            Some(CachedOutcome::Failure { id, .. }) => Some(id),
            _ => None,
        }
    }
}

/// Environment snapshot used by the credential cipher. Secret values are redacted in Debug output.
#[derive(Clone, Default)]
pub struct CredentialEnv {
    secret: Option<Zeroizing<String>>,
    secret_file: Option<String>,
}

impl std::fmt::Debug for CredentialEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialEnv")
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("secret_file", &self.secret_file)
            .finish()
    }
}

impl CredentialEnv {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn from_process() -> Self {
        Self::from_witcode_env(&WitcodeEnv::from_process())
    }

    pub fn from_witcode_env(env: &WitcodeEnv) -> Self {
        let secret = env
            .get("WITCODE_CREDENTIAL_SECRET")
            .map(|value| Zeroizing::new(value.to_string()));
        let secret_file = env
            .get("WITCODE_CREDENTIAL_SECRET_FILE")
            .map(|value| value.to_string());
        Self {
            secret,
            secret_file,
        }
    }

    pub fn with_secret(mut self, secret: impl Into<String>) -> Self {
        self.secret = Some(Zeroizing::new(secret.into()));
        self
    }

    pub fn with_secret_file(mut self, path: impl Into<String>) -> Self {
        self.secret_file = Some(path.into());
        self
    }

    fn secret_str(&self) -> Option<&str> {
        self.secret.as_deref().map(String::as_str)
    }

    fn secret_file_str(&self) -> Option<&str> {
        self.secret_file.as_deref()
    }
}

pub trait CredentialCipher: Send + Sync {
    fn initialize(&self) -> Result<()>;
    fn needs_migration(&self, value: &str) -> bool;
    fn encrypt(&self, value: &str) -> Result<String>;
    fn decrypt(&self, value: &str) -> Result<String>;
    fn share_key_with_copied_credentials(
        &self,
        target_file_path: &Path,
        target_keyring: Option<&dyn KeyringProvider>,
    ) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialStoreResetEvent {
    pub status: ResetStatus,
    pub diagnostic: CredentialKeyFailureDiagnostic,
    pub cleared_entries: usize,
    pub backup_path: Option<PathBuf>,
    pub moved_secret_path: Option<PathBuf>,
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetStatus {
    Reset,
    Skipped,
    Failed,
}

impl CredentialStoreResetEvent {
    fn skipped(diagnostic: &CredentialKeyFailureDiagnostic) -> Self {
        Self {
            status: ResetStatus::Skipped,
            diagnostic: diagnostic.clone(),
            cleared_entries: 0,
            backup_path: None,
            moved_secret_path: None,
            error_code: None,
        }
    }
}

pub type CredentialKeyFailureCallback = Arc<dyn Fn(&CredentialKeyFailureDiagnostic) + Send + Sync>;
pub type CredentialStoreResetCallback = Arc<dyn Fn(&CredentialStoreResetEvent) + Send + Sync>;

pub struct SystemCredentialCipherOptions {
    pub file_path: PathBuf,
    pub env: CredentialEnv,
    pub keyring: Option<Arc<dyn KeyringProvider>>,
    pub cache: Option<Arc<KeyCache>>,
    pub private_file_fallback: bool,
    pub on_fallback: Option<CredentialKeyFailureCallback>,
    pub on_reset: Option<CredentialStoreResetCallback>,
}

impl SystemCredentialCipherOptions {
    pub fn new(file_path: impl Into<PathBuf>, env: CredentialEnv) -> Self {
        Self {
            file_path: file_path.into(),
            env,
            keyring: None,
            cache: None,
            private_file_fallback: false,
            on_fallback: None,
            on_reset: None,
        }
    }
}

pub struct SystemCredentialCipher {
    env: CredentialEnv,
    file_path: PathBuf,
    keyring: Arc<dyn KeyringProvider>,
    cache: Arc<KeyCache>,
    private_file_fallback: bool,
    on_fallback: Option<CredentialKeyFailureCallback>,
    on_reset: Option<CredentialStoreResetCallback>,
    explicit_managed_secret:
        Mutex<Option<std::result::Result<Option<Zeroizing<String>>, CachedError>>>,
}

impl std::fmt::Debug for SystemCredentialCipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemCredentialCipher")
            .field("file_path", &self.file_path)
            .field("keyring", &"<provider>")
            .finish()
    }
}

pub(crate) fn appended_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn unavailable(diagnostic: Option<CredentialKeyFailureDiagnostic>) -> StorageError {
    StorageError::SecureStorageUnavailable {
        diagnostic,
        detail: String::new(),
    }
}

fn is_node_error_code(value: &str) -> bool {
    let bytes = value.as_bytes();
    if !(2..=64).contains(&bytes.len()) {
        return false;
    }
    if !bytes[0].is_ascii_uppercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

fn named_windows_error(name: &str) -> Option<u32> {
    match name {
        "ERROR_INVALID_PARAMETER" => Some(87),
        "ERROR_INVALID_FLAGS" => Some(1004),
        "ERROR_NOT_FOUND" => Some(1168),
        "ERROR_NO_SUCH_LOGON_SESSION" => Some(1312),
        "ERROR_BAD_USERNAME" => Some(2202),
        _ => None,
    }
}

fn parse_os_code_from_message(message: &str) -> Option<u32> {
    for prefix in ["Windows error code ", "os error "] {
        if let Some(start) = message.find(prefix) {
            let rest = &message[start + prefix.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() && digits.len() <= 10 {
                if let Ok(value) = digits.parse::<u32>() {
                    return Some(value);
                }
            }
        }
    }
    if let Some(start) = message.find("Windows ") {
        let rest = &message[start + "Windows ".len()..];
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_uppercase() || *c == '_')
            .collect();
        if let Some(value) = named_windows_error(&name) {
            return Some(value);
        }
    }
    None
}

fn store_unavailable(stage: CredentialKeyFailureStage, error: &SecretStoreError) -> StorageError {
    let mut diagnostic = CredentialKeyFailureDiagnostic::new(stage);
    diagnostic.error_code = error
        .code
        .as_deref()
        .filter(|code| is_node_error_code(code))
        .map(ToOwned::to_owned);
    diagnostic.os_code = error
        .os_code
        .or_else(|| parse_os_code_from_message(&error.message));
    unavailable(Some(diagnostic))
}

fn apply_key_failure(stage: CredentialKeyFailureStage, error: StorageError) -> StorageError {
    match error {
        StorageError::SecureStorageUnavailable {
            diagnostic: Some(_),
            ..
        } => error,
        StorageError::SecureStorageUnavailable { .. } => {
            unavailable(Some(CredentialKeyFailureDiagnostic::new(stage)))
        }
        StorageError::Io { source, .. } => {
            let mut diagnostic = CredentialKeyFailureDiagnostic::new(stage);
            diagnostic.os_code = source
                .raw_os_error()
                .and_then(|code| u32::try_from(code).ok());
            unavailable(Some(diagnostic))
        }
        StorageError::LockTimeout { .. } => error,
        // Decrypt errors never flow through key resolution; any other error maps to the stage.
        StorageError::CredentialDecryptFailed => error,
        _ => unavailable(Some(CredentialKeyFailureDiagnostic::new(stage))),
    }
}

fn diagnostic_from_error(error: &StorageError) -> Option<CredentialKeyFailureDiagnostic> {
    match error {
        StorageError::SecureStorageUnavailable {
            diagnostic: Some(diagnostic),
            ..
        } => Some(diagnostic.clone()),
        _ => None,
    }
}

fn read_optional_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(StorageError::io(path, error)),
    }
}

fn read_optional_text_lossy(path: &Path) -> Result<Option<String>> {
    match read_optional_bytes(path)? {
        Some(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        None => Ok(None),
    }
}

fn inspect_lstat_optional(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(StorageError::io(path, error)),
    }
}

#[cfg(unix)]
fn has_insecure_group_or_other_mode(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o077 != 0
}

#[cfg(not(unix))]
fn has_insecure_group_or_other_mode(_metadata: &fs::Metadata) -> bool {
    false
}

fn resolve_managed_secret(
    file_path: &Path,
    env: &CredentialEnv,
    discover_default: bool,
) -> Result<Option<Zeroizing<String>>> {
    let secret = env.secret_str().filter(|value| !value.is_empty());
    let secret_file = env.secret_file_str().filter(|value| !value.is_empty());
    if secret.is_some() && secret_file.is_some() {
        return Err(unavailable(Some(CredentialKeyFailureDiagnostic::new(
            CredentialKeyFailureStage::Config,
        ))));
    }
    if let Some(secret) = secret {
        return Ok(Some(Zeroizing::new(secret.to_string())));
    }
    let explicit = secret_file.is_some();
    if !explicit && !discover_default {
        return Ok(None);
    }
    let stage = if explicit {
        CredentialKeyFailureStage::Config
    } else {
        CredentialKeyFailureStage::Managed
    };
    let path = match secret_file {
        Some(explicit_path) => PathBuf::from(explicit_path),
        None => file_path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(CREDENTIAL_SECRET_FILE),
    };
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if !explicit && error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            let mut diagnostic = CredentialKeyFailureDiagnostic::new(stage);
            diagnostic.os_code = error
                .raw_os_error()
                .and_then(|code| u32::try_from(code).ok());
            return Err(unavailable(Some(diagnostic)));
        }
    };
    if !metadata.is_file() || (!explicit && has_insecure_group_or_other_mode(&metadata)) {
        return Err(unavailable(Some(CredentialKeyFailureDiagnostic::new(
            stage,
        ))));
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            let mut diagnostic = CredentialKeyFailureDiagnostic::new(stage);
            diagnostic.os_code = error
                .raw_os_error()
                .and_then(|code| u32::try_from(code).ok());
            return Err(unavailable(Some(diagnostic)));
        }
    };
    let value = String::from_utf8_lossy(&bytes).into_owned();
    let byte_len = value.len();
    if !(32..=4096).contains(&byte_len) {
        return Err(unavailable(Some(CredentialKeyFailureDiagnostic::new(
            stage,
        ))));
    }
    Ok(Some(Zeroizing::new(value)))
}

pub(crate) fn publish_private_secret_file(secret_path: &Path) -> Result<()> {
    let parent = secret_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|error| StorageError::io(parent, error))?;
    let temp_path = appended_suffix(
        secret_path,
        &format!(".{}.{}.tmp", std::process::id(), random_hex(12)),
    );
    let result = (|| -> Result<()> {
        let (_key, encoded) = generate_encoded_key()?;
        write_private_exclusive(&temp_path, encoded.as_bytes())?;
        match fs::hard_link(&temp_path, secret_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(StorageError::io(secret_path, error)),
        }
        Ok(())
    })();
    let _ = fs::remove_file(&temp_path);
    result
}

fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    let _ = getrandom::fill(&mut buffer);
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn write_private_exclusive(path: &Path, content: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| StorageError::io(path, error))?;
    file.write_all(content)
        .map_err(|error| StorageError::io(path, error))?;
    file.flush().map_err(|error| StorageError::io(path, error))
}

pub(crate) fn is_os_source_pinned(file_path: &Path) -> Result<bool> {
    let source_path = file_path
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join(CREDENTIAL_SOURCE_FILE);
    let marker = read_optional_text_lossy(&source_path)?;
    Ok(marker.as_deref() == Some(OS_SOURCE_MARKER))
}

fn record_values(raw: Option<&[u8]>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    if raw.is_empty() {
        return Vec::new();
    }
    let Ok(value) = serde_json::from_slice::<Value>(raw) else {
        return Vec::new();
    };
    match value {
        Value::Object(map) => map
            .into_values()
            .filter_map(|entry| entry.as_str().map(ToOwned::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

fn read_os_key_fingerprints(file_path: &Path) -> Result<HashSet<String>> {
    let raw = read_optional_text_lossy(file_path)?.unwrap_or_default();
    let mut fingerprints = HashSet::new();
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return Ok(fingerprints);
    };
    let Value::Object(map) = value else {
        return Ok(fingerprints);
    };
    for entry in map.values() {
        let Some(text) = entry.as_str() else {
            continue;
        };
        let Some(rest) = text.strip_prefix(OS_CIPHERTEXT_PREFIX) else {
            continue;
        };
        let fingerprint = rest.split(':').next().unwrap_or("");
        if is_key_fingerprint(fingerprint) {
            fingerprints.insert(fingerprint.to_string());
        }
    }
    Ok(fingerprints)
}

fn default_process_key_cache() -> Arc<KeyCache> {
    static CACHE: std::sync::OnceLock<Arc<KeyCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Arc::new(KeyCache::new())).clone()
}

impl SystemCredentialCipher {
    pub fn new(options: SystemCredentialCipherOptions) -> Self {
        let file_path = resolve_lexical_path(&options.file_path);
        let injected_keyring = options.keyring.is_some();
        let keyring: Arc<dyn KeyringProvider> = match options.keyring {
            Some(provider) => provider,
            None => Arc::new(SystemKeyring::system_default()),
        };
        let cache = options.cache.unwrap_or_else(|| {
            if injected_keyring {
                Arc::new(KeyCache::new())
            } else {
                default_process_key_cache()
            }
        });
        Self {
            env: options.env,
            file_path,
            keyring,
            cache,
            private_file_fallback: options.private_file_fallback,
            on_fallback: options.on_fallback,
            on_reset: options.on_reset,
            explicit_managed_secret: Mutex::new(None),
        }
    }

    pub fn file_path(&self) -> &Path {
        &self.file_path
    }

    pub fn cache(&self) -> &Arc<KeyCache> {
        &self.cache
    }

    fn get_explicit_managed_secret(&self) -> Result<Option<Zeroizing<String>>> {
        {
            let guard = self
                .explicit_managed_secret
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(cached) = guard.as_ref() {
                return match cached {
                    Ok(value) => Ok(value.clone()),
                    Err(error) => Err(error.clone().into_error()),
                };
            }
        }
        let computed = resolve_managed_secret(&self.file_path, &self.env, false);
        let mut guard = self
            .explicit_managed_secret
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = guard.as_ref() {
            return match cached {
                Ok(value) => Ok(value.clone()),
                Err(error) => Err(error.clone().into_error()),
            };
        }
        match computed {
            Ok(value) => {
                *guard = Some(Ok(value.clone()));
                Ok(value)
            }
            Err(error) => {
                let snapshot =
                    CachedError::from_error(&error).unwrap_or_else(|| CachedError::Unavailable {
                        diagnostic: diagnostic_from_error(&error).or_else(|| {
                            Some(CredentialKeyFailureDiagnostic::new(
                                CredentialKeyFailureStage::Config,
                            ))
                        }),
                        detail: String::new(),
                    });
                let returned = snapshot.clone();
                *guard = Some(Err(snapshot));
                Err(returned.into_error())
            }
        }
    }

    fn resolve_key_locked(
        &self,
        create: bool,
        stage: &mut CredentialKeyFailureStage,
    ) -> Result<KeyMaterial> {
        let directory = self
            .file_path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .to_path_buf();
        let source_path = directory.join(CREDENTIAL_SOURCE_FILE);

        *stage = CredentialKeyFailureStage::Source;
        let pinned_source = read_optional_text_lossy(&source_path)?;
        if let Some(pinned) = pinned_source.as_deref() {
            if pinned != OS_SOURCE_MARKER {
                return Err(unavailable(None));
            }
        }

        *stage = CredentialKeyFailureStage::File;
        let raw_bytes = read_optional_bytes(&self.file_path)?;
        let raw = match raw_bytes.as_deref() {
            Some(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            None => String::new(),
        };
        let generation = credential_generation(&self.file_path)?;
        let use_os = pinned_source.is_some() || raw.contains(OS_CIPHERTEXT_PREFIX);
        if !use_os {
            *stage = CredentialKeyFailureStage::Managed;
            let discovered =
                resolve_managed_secret(&self.file_path, &CredentialEnv::empty(), true)?;
            if let Some(value) = discovered {
                return Ok(KeyMaterial {
                    key: Zeroizing::new(digest_bytes(value.as_bytes())),
                    source: KeySource::Env,
                    legacy_secret: Some(value),
                    generation,
                });
            }
            if raw.contains(ENV_CIPHERTEXT_PREFIX) {
                return Err(unavailable(None));
            }
        }

        let unbound = create && !use_os && !raw.contains(SYSTEM_PREFIX);
        let attempt: Result<Option<String>> = (|| {
            *stage = CredentialKeyFailureStage::Read;
            let mut encoded = match self.keyring.get(&self.file_path) {
                Ok(value) => value,
                Err(error) => return Err(store_unavailable(*stage, &error)),
            };
            if encoded.is_none() && unbound {
                *stage = CredentialKeyFailureStage::Create;
                let (_key, generated) = generate_encoded_key()?;
                if let Err(error) = self.keyring.set(&self.file_path, &generated) {
                    return Err(store_unavailable(*stage, &error));
                }
                *stage = CredentialKeyFailureStage::Verify;
                match self.keyring.get(&self.file_path) {
                    Ok(Some(value)) if value == generated => {}
                    Ok(_) => return Err(unavailable(None)),
                    Err(error) => return Err(store_unavailable(*stage, &error)),
                }
                encoded = Some(generated);
            }
            *stage = if encoded.is_some() {
                CredentialKeyFailureStage::Invalid
            } else {
                CredentialKeyFailureStage::Missing
            };
            match encoded {
                Some(value) if is_encoded_key(&value) => Ok(Some(value)),
                _ => Err(unavailable(None)),
            }
        })();

        let encoded = match attempt {
            Ok(Some(value)) => value,
            Ok(None) => return Err(unavailable(None)),
            Err(error) => {
                if self.private_file_fallback && unbound {
                    let wrapped = apply_key_failure(*stage, error);
                    let reason = diagnostic_from_error(&wrapped)
                        .unwrap_or_else(|| CredentialKeyFailureDiagnostic::new(*stage));
                    *stage = CredentialKeyFailureStage::Fallback;
                    let secret_path = directory.join(CREDENTIAL_SECRET_FILE);
                    publish_private_secret_file(&secret_path)?;
                    let value =
                        resolve_managed_secret(&self.file_path, &CredentialEnv::empty(), true)?
                            .ok_or_else(|| unavailable(None))?;
                    if let Some(callback) = &self.on_fallback {
                        callback(&reason);
                    }
                    return Ok(KeyMaterial {
                        key: Zeroizing::new(digest_bytes(value.as_bytes())),
                        source: KeySource::Env,
                        legacy_secret: Some(value),
                        generation,
                    });
                }
                return Err(error);
            }
        };

        *stage = CredentialKeyFailureStage::Invalid;
        let key = decode_encoded_key(&encoded).ok_or_else(|| unavailable(None))?;
        *stage = CredentialKeyFailureStage::Pin;
        if pinned_source.is_none() {
            atomic_write_private_text_file(&source_path, OS_SOURCE_MARKER)?;
        }
        Ok(KeyMaterial {
            key: Zeroizing::new(key),
            source: KeySource::Os,
            legacy_secret: None,
            generation,
        })
    }

    fn get_key(&self, create: bool) -> Result<KeyMaterial> {
        if let Some(secret) = self.get_explicit_managed_secret()? {
            return Ok(KeyMaterial {
                key: Zeroizing::new(digest_bytes(secret.as_bytes())),
                source: KeySource::Env,
                legacy_secret: Some(secret),
                generation: String::new(),
            });
        }
        if let Some(cached) = self.cache.get(&self.file_path) {
            match cached {
                CachedOutcome::Success(material) => {
                    let generation = credential_generation(&self.file_path)?;
                    if material.generation == generation {
                        return Ok(material);
                    }
                    self.cache.remove(&self.file_path);
                }
                CachedOutcome::Failure { error, .. } => return Err(error.into_error()),
            }
        }
        let keyring_lock_path = appended_suffix(&self.file_path, ".keyring");
        let result = with_file_lock(&keyring_lock_path, || {
            let mut stage = CredentialKeyFailureStage::Source;
            let outcome = self.resolve_key_locked(create, &mut stage);
            outcome.map_err(|error| apply_key_failure(stage, error))
        });
        match result {
            Ok(material) => {
                self.cache
                    .insert_success(self.file_path.clone(), material.clone());
                Ok(material)
            }
            Err(error) => {
                if let Some(snapshot) = CachedError::from_error(&error) {
                    let id = self.cache.insert_failure(self.file_path.clone(), snapshot);
                    if self.private_file_fallback {
                        if let StorageError::SecureStorageUnavailable {
                            diagnostic: Some(diagnostic),
                            ..
                        } = &error
                        {
                            if diagnostic.stage.triggers_bound_reset() {
                                let event = reset_bound_credential_store(
                                    &self.file_path,
                                    &self.cache,
                                    Some(id),
                                    diagnostic,
                                );
                                if let Some(callback) = &self.on_reset {
                                    callback(&event);
                                }
                            }
                        }
                    }
                }
                Err(error)
            }
        }
    }

    fn decrypt_v2(&self, value: &str) -> Result<String> {
        let rest = &value[SYSTEM_PREFIX.len()..];
        let parts: Vec<&str> = rest.split(':').collect();
        if parts.len() != 3
            || parts.iter().any(|part| part.is_empty())
            || !matches!(parts[0], "os" | "env")
            || !is_key_fingerprint(parts[1])
        {
            return Err(decrypt_error());
        }
        let material = self.get_key(false)?;
        if parts[0] != material.source.as_str() {
            return Err(unavailable(None));
        }
        if key_fingerprint(&material.key) != parts[1] {
            return Err(unavailable(None));
        }
        open(parts[2], &material.key)
    }
}

impl CredentialCipher for SystemCredentialCipher {
    fn initialize(&self) -> Result<()> {
        self.get_key(true).map(|_| ())
    }

    fn needs_migration(&self, value: &str) -> bool {
        !value.starts_with(SYSTEM_PREFIX)
    }

    fn encrypt(&self, value: &str) -> Result<String> {
        let material = self.get_key(true)?;
        let fingerprint = key_fingerprint(&material.key);
        let sealed = seal(value, &material.key)?;
        Ok(format!(
            "{SYSTEM_PREFIX}{}:{}:{}",
            material.source.as_str(),
            fingerprint,
            sealed
        ))
    }

    fn decrypt(&self, value: &str) -> Result<String> {
        if !value.starts_with(SYSTEM_PREFIX) {
            if value.starts_with("enc:") && !value.starts_with(LEGACY_PREFIX) {
                return Err(decrypt_error());
            }
            let material = self.get_key(true)?;
            let keys = legacy_key_candidates_for(
                material.legacy_secret.as_ref().map(|value| value.as_str()),
                &LegacyKeyContext::current(),
            );
            return LegacyCredentialCipher::from_keys(keys).decrypt(value);
        }
        self.decrypt_v2(value)
    }

    fn share_key_with_copied_credentials(
        &self,
        target_file_path: &Path,
        target_keyring: Option<&dyn KeyringProvider>,
    ) -> Result<()> {
        let target = resolve_lexical_path(target_file_path);
        if target == self.file_path {
            return Ok(());
        }
        let source_prints = read_os_key_fingerprints(&self.file_path)?;
        let target_prints = read_os_key_fingerprints(&target)?;
        let source_pinned = is_os_source_pinned(&self.file_path)?;
        let target_pinned = is_os_source_pinned(&target)?;
        enum RequiredFingerprint {
            Any,
            Specific(String),
        }
        let required = if target_prints.len() == 1 {
            let fingerprint = target_prints.iter().next().expect("len 1").clone();
            if !source_prints.contains(&fingerprint) {
                return Ok(());
            }
            RequiredFingerprint::Specific(fingerprint)
        } else if target_prints.is_empty() && target_pinned && source_pinned {
            RequiredFingerprint::Any
        } else {
            return Ok(());
        };
        let default_keyring;
        let provider: &dyn KeyringProvider = match target_keyring {
            Some(provider) => provider,
            None => {
                default_keyring = self.keyring.clone();
                default_keyring.as_ref()
            }
        };
        let registered = provider.get(&target).map_err(|_| unavailable(None))?;
        let registered_fingerprint = match registered.as_deref() {
            None => None,
            Some(value) => encoded_key_fingerprint(value),
        };
        if let Some(fingerprint) = registered_fingerprint.as_deref() {
            let satisfied = match &required {
                RequiredFingerprint::Any => true,
                RequiredFingerprint::Specific(required) => required == fingerprint,
            };
            if satisfied {
                return Ok(());
            }
        }
        let material = self.get_key(false)?;
        if material.source != KeySource::Os {
            return Ok(());
        }
        if let RequiredFingerprint::Specific(required) = &required {
            if key_fingerprint(&material.key) != *required {
                return Ok(());
            }
        }
        let encoded = encode_key(&material.key);
        let target_lock_path = appended_suffix(&target, ".keyring");
        with_file_lock(&target_lock_path, || {
            let inner = (|| -> Result<()> {
                let existing = provider.get(&target).map_err(|_| unavailable(None))?;
                if existing.as_deref() == Some(encoded.as_str()) {
                    return Ok(());
                }
                if existing.is_some() {
                    return Err(unavailable(None));
                }
                provider
                    .set(&target, &encoded)
                    .map_err(|_| unavailable(None))?;
                let verify = provider.get(&target).map_err(|_| unavailable(None))?;
                if verify.as_deref() != Some(encoded.as_str()) {
                    return Err(unavailable(None));
                }
                Ok(())
            })();
            inner.map_err(|error| match error {
                StorageError::SecureStorageUnavailable { .. } => error,
                _ => unavailable(None),
            })
        })
    }
}

/// Write a credential container while holding the credential file lock.
pub fn write_credential_record_locked(file_path: &Path, record: &CredentialRecord) -> Result<()> {
    let resolved = resolve_lexical_path(file_path);
    let os_values: Vec<&String> = record
        .values()
        .filter(|value| value.starts_with(OS_CIPHERTEXT_PREFIX))
        .collect();
    if !os_values.is_empty() && !is_os_source_pinned(&resolved)? {
        let raw = read_optional_bytes(&resolved)?;
        let existing: HashSet<String> = record_values(raw.as_deref()).into_iter().collect();
        if os_values.iter().any(|value| !existing.contains(*value)) {
            return Err(unavailable(None));
        }
    }
    let mut content = serde_json::to_string_pretty(record)
        .map_err(|error| StorageError::json(&resolved, error.to_string()))?;
    content.push('\n');
    atomic_write_private_text_file(&resolved, &content)
}

/// Port of `prepareServerCredentialStorage` (Desktop explicit preparation).
pub fn prepare_server_credential_storage(file_path: &Path, env: &CredentialEnv) -> Result<()> {
    let has_secret = env
        .secret_str()
        .map(|value| !value.is_empty())
        .unwrap_or(false);
    let has_secret_file = env
        .secret_file_str()
        .map(|value| !value.is_empty())
        .unwrap_or(false);
    if has_secret || has_secret_file {
        return Ok(());
    }
    let resolved = resolve_lexical_path(file_path);
    with_file_lock(&resolved, || {
        with_file_lock(&appended_suffix(&resolved, ".keyring"), || {
            prepare_credential_secret_locked(&resolved)
        })
    })
}

/// Caller must hold the credential file lock then the keyring lock.
pub fn prepare_credential_secret_locked(file_path: &Path) -> Result<()> {
    let resolved = resolve_lexical_path(file_path);
    let directory = resolved
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .to_path_buf();
    let secret_path = directory.join(CREDENTIAL_SECRET_FILE);
    if inspect_lstat_optional(&secret_path)?.is_some() {
        return Ok(());
    }
    let source_path = directory.join(CREDENTIAL_SOURCE_FILE);
    if let Some(pinned) = read_optional_text_lossy(&source_path)? {
        if pinned != OS_SOURCE_MARKER {
            return Err(unavailable(None));
        }
        return Ok(());
    }
    let raw = read_optional_text_lossy(&resolved)?.unwrap_or_default();
    if raw.contains(SYSTEM_PREFIX) {
        return Ok(());
    }
    publish_private_secret_file(&secret_path)
}

/// Port of `resetBoundCredentialStore`. Pass `failed_failure_id = None` for a manual reset.
pub fn reset_bound_credential_store(
    file_path: &Path,
    cache: &KeyCache,
    failed_failure_id: Option<u64>,
    diagnostic: &CredentialKeyFailureDiagnostic,
) -> CredentialStoreResetEvent {
    let resolved = resolve_lexical_path(file_path);
    let outcome: Result<CredentialStoreResetEvent> = with_file_lock(&resolved, || {
        with_file_lock(&appended_suffix(&resolved, ".keyring"), || {
            if let Some(id) = failed_failure_id {
                if !cache.matches_failure(&resolved, id) {
                    return Ok(CredentialStoreResetEvent::skipped(diagnostic));
                }
            }
            let directory = resolved
                .parent()
                .unwrap_or_else(|| Path::new(""))
                .to_path_buf();
            let secret_path = directory.join(CREDENTIAL_SECRET_FILE);
            let raw = read_optional_bytes(&resolved)?;
            let text = match raw.as_deref() {
                Some(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                None => String::new(),
            };
            let clear;
            let mut move_secret = false;
            if diagnostic.stage == CredentialKeyFailureStage::Managed {
                let valid = resolve_managed_secret(&resolved, &CredentialEnv::empty(), true)
                    .map(|value| value.is_some())
                    .unwrap_or(false);
                if valid {
                    return Ok(CredentialStoreResetEvent::skipped(diagnostic));
                }
                move_secret = inspect_lstat_optional(&secret_path)?.is_some();
                clear = text.contains(ENV_CIPHERTEXT_PREFIX);
                if !clear && !move_secret {
                    return Ok(CredentialStoreResetEvent::skipped(diagnostic));
                }
            } else {
                if !is_os_source_pinned(&resolved)? && !text.contains(OS_CIPHERTEXT_PREFIX) {
                    return Ok(CredentialStoreResetEvent::skipped(diagnostic));
                }
                clear = raw.is_some();
            }
            let mut backup_path: Option<PathBuf> = None;
            let mut cleared_entries = 0usize;
            if clear {
                if let Some(bytes) = raw.as_deref() {
                    let backup = appended_suffix(
                        &resolved,
                        &format!(".key-unavailable-{}.bak", Uuid::new_v4()),
                    );
                    write_private_exclusive(&backup, bytes)?;
                    let written =
                        fs::read(&backup).map_err(|error| StorageError::io(&backup, error))?;
                    if written != bytes {
                        return Err(StorageError::io(
                            &backup,
                            std::io::Error::other("Credential backup verification failed"),
                        ));
                    }
                    backup_path = Some(backup);
                }
            }
            let generation_path = appended_suffix(&resolved, ".recovery-generation");
            atomic_write_private_text_file(&generation_path, &Uuid::new_v4().to_string())?;
            if clear && raw.is_some() {
                atomic_write_private_text_file(&resolved, "{}\n")?;
                cleared_entries = record_values(raw.as_deref()).len();
            }
            let source_path = directory.join(CREDENTIAL_SOURCE_FILE);
            match fs::remove_file(&source_path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(StorageError::io(&source_path, error)),
            }
            let mut moved_secret_path: Option<PathBuf> = None;
            if move_secret {
                let destination =
                    appended_suffix(&secret_path, &format!(".invalid-{}.bak", Uuid::new_v4()));
                fs::rename(&secret_path, &destination)
                    .map_err(|error| StorageError::io(&destination, error))?;
                moved_secret_path = Some(destination);
            }
            cache.remove(&resolved);
            Ok(CredentialStoreResetEvent {
                status: ResetStatus::Reset,
                diagnostic: diagnostic.clone(),
                cleared_entries,
                backup_path,
                moved_secret_path,
                error_code: None,
            })
        })
    });
    match outcome {
        Ok(event) => event,
        Err(error) => CredentialStoreResetEvent {
            status: ResetStatus::Failed,
            diagnostic: diagnostic.clone(),
            cleared_entries: 0,
            backup_path: None,
            moved_secret_path: None,
            error_code: error
                .code()
                .filter(|code| is_node_error_code(code))
                .map(ToOwned::to_owned),
        },
    }
}

/// Port of `migrateCredentialRecord`: returns `None` when nothing changed.
pub fn migrate_credential_record(
    record: &CredentialRecord,
    cipher: &dyn CredentialCipher,
) -> Result<Option<CredentialRecord>> {
    if !record.values().any(|value| cipher.needs_migration(value)) {
        return Ok(None);
    }
    for value in record.values() {
        if cipher.needs_migration(value) {
            continue;
        }
        match cipher.decrypt(value) {
            Ok(_) => {}
            Err(error) if error.is_credential_decrypt_error() => continue,
            Err(error) => return Err(error),
        }
    }
    let mut next = record.clone();
    let mut changed = false;
    for (key, value) in record {
        if !cipher.needs_migration(value) {
            continue;
        }
        let plain = match cipher.decrypt(value) {
            Ok(plain) => plain,
            Err(error) if error.is_credential_decrypt_error() => continue,
            Err(error) => return Err(error),
        };
        next.insert(key.clone(), cipher.encrypt(&plain)?);
        changed = true;
    }
    Ok(if changed { Some(next) } else { None })
}

/// Service name used for system keyring entries (`WitCode Credential Encryption`).
pub fn system_service_name() -> &'static str {
    SYSTEM_SERVICE
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atomic_file::{backup_corrupt_file, with_file_lock};
    use crate::credentials::credential_file::CredentialStore;
    use crate::credentials::format::key_fingerprint;
    use crate::credentials::keyring::{InMemorySecretStore, SecretStore};
    use crate::credentials::legacy::legacy_key_candidates;
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicUsize;
    use tempfile::TempDir;

    const PLAIN: &str = "fixture-plaintext-凭据";

    fn memory_keyring() -> (Arc<InMemorySecretStore>, Arc<dyn KeyringProvider>) {
        let store = Arc::new(InMemorySecretStore::new());
        let provider: Arc<dyn KeyringProvider> = Arc::new(SystemKeyring::with_store(store.clone()));
        (store, provider)
    }

    fn cipher_for(
        dir: &TempDir,
        env: CredentialEnv,
        keyring: Option<Arc<dyn KeyringProvider>>,
    ) -> SystemCredentialCipher {
        let mut options =
            SystemCredentialCipherOptions::new(dir.path().join("credentials.json"), env);
        options.keyring = keyring;
        SystemCredentialCipher::new(options)
    }

    #[test]
    fn env_secret_encrypts_and_decrypts_v2_env() {
        let dir = TempDir::new().unwrap();
        let cipher = cipher_for(
            &dir,
            CredentialEnv::empty().with_secret("fixture-managed-secret"),
            None,
        );
        assert!(cipher.needs_migration("plain"));
        let encrypted = cipher.encrypt(PLAIN).unwrap();
        assert!(encrypted.starts_with("enc:v2:env:f68b1fae3358a297e3b7f910:"));
        assert_eq!(cipher.decrypt(&encrypted).unwrap(), PLAIN);
        // Fixture vector decrypts with the same managed secret.
        let fixture = "enc:v2:env:f68b1fae3358a297e3b7f910:ABEiM0RVZneImaq7.u3bqiX4dFNlDG1E2rS7cvQ.0b9jt5ulgFDad7qayVYz7oyxPV30Ft7X";
        assert_eq!(cipher.decrypt(fixture).unwrap(), PLAIN);
        assert!(!cipher.needs_migration(&encrypted));
        assert!(matches!(
            cipher.decrypt("enc:v2:os:630dcd2966c4336691125448:ABEiM0RVZneImaq7.XfFXZim6uMnsczfoxTy1VA.vO-IxzoVLjMYDKF1FPjnRU0vVtK_jPYZ"),
            Err(StorageError::SecureStorageUnavailable { .. })
        ));
    }

    #[test]
    fn os_key_is_created_verified_and_pinned_in_keyring() {
        let dir = TempDir::new().unwrap();
        let (store, provider) = memory_keyring();
        let cipher = cipher_for(&dir, CredentialEnv::empty(), Some(provider.clone()));
        cipher.initialize().unwrap();
        let encrypted = cipher.encrypt(PLAIN).unwrap();
        assert!(encrypted.starts_with("enc:v2:os:"));
        let path = dir.path().join("credentials.json");
        let account = SystemKeyring::account_for(&path);
        let stored = store.get(SYSTEM_SERVICE, &account).unwrap().unwrap();
        assert!(is_encoded_key(&stored));
        let key = decode_encoded_key(&stored).unwrap();
        assert!(encrypted.contains(&key_fingerprint(&key)));
        assert_eq!(cipher.decrypt(&encrypted).unwrap(), PLAIN);
        let source = fs::read_to_string(dir.path().join("credential-source")).unwrap();
        assert_eq!(source, "os\n");

        // Fixture vector decrypts once we arrange the same OS key in the keyring.
        store
            .set(
                SYSTEM_SERVICE,
                &account,
                "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
            )
            .unwrap();
        cipher.cache().clear();
        let fixture = "enc:v2:os:630dcd2966c4336691125448:ABEiM0RVZneImaq7.XfFXZim6uMnsczfoxTy1VA.vO-IxzoVLjMYDKF1FPjnRU0vVtK_jPYZ";
        assert_eq!(cipher.decrypt(fixture).unwrap(), PLAIN);
    }

    #[test]
    fn keyring_failure_reports_diagnostic_and_caches_failure() {
        struct FailingStore {
            calls: AtomicUsize,
        }
        impl SecretStore for FailingStore {
            fn get(
                &self,
                _service: &str,
                _account: &str,
            ) -> std::result::Result<Option<String>, SecretStoreError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(SecretStoreError {
                    message: "Windows error code 1312".to_string(),
                    code: Some("PlatformFailure".to_string()),
                    os_code: None,
                })
            }
            fn set(
                &self,
                _service: &str,
                _account: &str,
                _value: &str,
            ) -> std::result::Result<(), SecretStoreError> {
                Err(SecretStoreError::new("unexpected"))
            }
            fn delete(
                &self,
                _service: &str,
                _account: &str,
            ) -> std::result::Result<(), SecretStoreError> {
                Err(SecretStoreError::new("unexpected"))
            }
        }
        let failing = Arc::new(FailingStore {
            calls: AtomicUsize::new(0),
        });
        let provider: Arc<dyn KeyringProvider> =
            Arc::new(SystemKeyring::with_store(failing.clone()));
        let dir = TempDir::new().unwrap();
        let cipher = cipher_for(&dir, CredentialEnv::empty(), Some(provider));
        let error = cipher.encrypt("value").unwrap_err();
        assert_eq!(
            error.code(),
            Some(crate::error::CREDENTIAL_SECURE_STORAGE_UNAVAILABLE_CODE)
        );
        match &error {
            StorageError::SecureStorageUnavailable {
                diagnostic: Some(d),
                ..
            } => {
                assert_eq!(d.stage, CredentialKeyFailureStage::Read);
                assert_eq!(d.os_code, Some(1312));
            }
            other => panic!("unexpected error: {other:?}"),
        }
        // Failure is cached for process lifetime: no second keyring call.
        let second = cipher.encrypt("value").unwrap_err();
        assert_eq!(
            second.code(),
            Some(crate::error::CREDENTIAL_SECURE_STORAGE_UNAVAILABLE_CODE)
        );
        assert_eq!(failing.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn private_file_fallback_publishes_secret_and_pins_env_source() {
        let dir = TempDir::new().unwrap();
        let provider: Arc<dyn KeyringProvider> = Arc::new(SystemKeyring::with_store(Arc::new(
            crate::credentials::keyring::UnavailableSecretStore,
        )));
        let mut options = SystemCredentialCipherOptions::new(
            dir.path().join("credentials.json"),
            CredentialEnv::empty(),
        );
        options.keyring = Some(provider);
        options.private_file_fallback = true;
        let cipher = SystemCredentialCipher::new(options);
        let encrypted = cipher.encrypt(PLAIN).unwrap();
        assert!(encrypted.starts_with("enc:v2:env:"));
        let secret = dir.path().join("credential-secret");
        let content = fs::read_to_string(&secret).unwrap();
        assert!(is_encoded_key(&content));
        assert!(!dir.path().join("credential-source").exists());

        // A fresh cipher discovers the secret file before touching the keyring.
        let (_s2, provider2) = memory_keyring();
        let fresh = cipher_for(&dir, CredentialEnv::empty(), Some(provider2));
        assert_eq!(fresh.decrypt(&encrypted).unwrap(), PLAIN);
    }

    #[test]
    fn bound_store_reset_backs_up_generation_and_clears_binding() {
        let dir = TempDir::new().unwrap();
        let (store, provider) = memory_keyring();
        let cipher = cipher_for(&dir, CredentialEnv::empty(), Some(provider));
        cipher.initialize().unwrap();
        let encrypted = cipher.encrypt(PLAIN).unwrap();
        let record: CredentialRecord = BTreeMap::from([("token".to_string(), encrypted.clone())]);
        write_credential_record_locked(&dir.path().join("credentials.json"), &record).unwrap();
        let diagnostic = CredentialKeyFailureDiagnostic {
            stage: CredentialKeyFailureStage::Missing,
            error_code: None,
            os_code: Some(1168),
        };
        // Seed the cache failure identity to pass the upstream failed-load guard.
        let id = cipher.cache().insert_failure(
            cipher.file_path().to_path_buf(),
            CachedError::Unavailable {
                diagnostic: Some(diagnostic.clone()),
                detail: String::new(),
            },
        );
        let event = reset_bound_credential_store(
            &dir.path().join("credentials.json"),
            cipher.cache(),
            Some(id),
            &diagnostic,
        );
        assert_eq!(event.status, ResetStatus::Reset);
        assert_eq!(event.cleared_entries, 1);
        let backup = event.backup_path.unwrap();
        assert!(backup.to_string_lossy().contains(".key-unavailable-"));
        assert!(fs::read_to_string(&backup).unwrap().contains(&encrypted));
        assert_eq!(
            fs::read_to_string(dir.path().join("credentials.json")).unwrap(),
            "{}\n"
        );
        assert!(!dir.path().join("credential-source").exists());
        let generation =
            fs::read_to_string(dir.path().join("credentials.json.recovery-generation")).unwrap();
        assert!(!generation.is_empty());
        // Cache entry was removed, so next use reloads and creates a new OS key.
        assert!(cipher
            .cache()
            .cached_failure_id(cipher.file_path())
            .is_none());
        assert!(store
            .get(
                SYSTEM_SERVICE,
                &SystemKeyring::account_for(cipher.file_path())
            )
            .unwrap()
            .is_some());
        // Skipped when cache identity does not match.
        let skipped = reset_bound_credential_store(
            &dir.path().join("credentials.json"),
            cipher.cache(),
            Some(id),
            &diagnostic,
        );
        assert_eq!(skipped.status, ResetStatus::Skipped);
    }

    #[test]
    fn credential_store_migrates_legacy_values_and_checks_expected() {
        let dir = TempDir::new().unwrap();
        let legacy = LegacyCredentialCipher::from_keys(legacy_key_candidates(None));
        let legacy_value = legacy.encrypt("legacy-secret").unwrap();
        let record: CredentialRecord = BTreeMap::from([("k1".to_string(), legacy_value)]);
        write_credential_record_locked(&dir.path().join("credentials.json"), &record).unwrap();

        let (store, provider) = memory_keyring();
        let cipher = Arc::new(cipher_for(&dir, CredentialEnv::empty(), Some(provider)));
        cipher.initialize().unwrap();
        let credential_store = CredentialStore::new(dir.path().join("credentials.json"), cipher);
        let loaded = credential_store.load("k1").unwrap().unwrap();
        assert_eq!(loaded, "legacy-secret");
        let raw: Value =
            serde_json::from_str(&fs::read_to_string(dir.path().join("credentials.json")).unwrap())
                .unwrap();
        assert!(raw["k1"].as_str().unwrap().starts_with("enc:v2:os:"));

        // update_many expected check: mismatch returns false without writing.
        let changed = credential_store
            .update_many(
                &BTreeMap::from([("k1".to_string(), Some("new".to_string()))]),
                Some(&BTreeMap::from([(
                    "k1".to_string(),
                    Some("wrong".to_string()),
                )])),
            )
            .unwrap();
        assert!(!changed);
        let changed = credential_store
            .update_many(
                &BTreeMap::from([
                    ("k1".to_string(), Some("new".to_string())),
                    ("k2".to_string(), Some("second".to_string())),
                ]),
                Some(&BTreeMap::from([(
                    "k1".to_string(),
                    Some("legacy-secret".to_string()),
                )])),
            )
            .unwrap();
        assert!(changed);
        assert_eq!(credential_store.load("k1").unwrap().unwrap(), "new");
        assert_eq!(credential_store.load("k2").unwrap().unwrap(), "second");
        assert_eq!(store.snapshot_keys().len(), 1);
        credential_store.delete("k1").unwrap();
        assert!(credential_store.load("k1").unwrap().is_none());
    }

    #[test]
    fn share_key_registers_same_key_for_copied_credentials() {
        let dir = TempDir::new().unwrap();
        let (store, provider) = memory_keyring();
        let source_dir = dir.path().join("source");
        let target_dir = dir.path().join("target");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&target_dir).unwrap();
        let source_file = source_dir.join("credentials.json");
        let target_file = target_dir.join("credentials.json");
        let mut options = SystemCredentialCipherOptions::new(&source_file, CredentialEnv::empty());
        options.keyring = Some(provider.clone());
        let source_cipher = SystemCredentialCipher::new(options);
        source_cipher.initialize().unwrap();
        let encrypted = source_cipher.encrypt(PLAIN).unwrap();
        let record: CredentialRecord = BTreeMap::from([("token".to_string(), encrypted.clone())]);
        write_credential_record_locked(&source_file, &record).unwrap();
        // Simulate copying credentials.json + credential-source to target dir.
        fs::copy(&source_file, &target_file).unwrap();
        fs::copy(
            source_dir.join("credential-source"),
            target_dir.join("credential-source"),
        )
        .unwrap();
        assert!(provider.get(&target_file).unwrap().is_none());
        source_cipher
            .share_key_with_copied_credentials(&target_file, Some(provider.as_ref()))
            .unwrap();
        let source_key = provider.get(&source_file).unwrap().unwrap();
        let target_key = provider.get(&target_file).unwrap().unwrap();
        assert_eq!(source_key, target_key);
        assert_eq!(
            store
                .get(SYSTEM_SERVICE, &SystemKeyring::account_for(&target_file))
                .unwrap()
                .as_deref(),
            Some(source_key.as_str())
        );
        // A fresh cipher at target can decrypt copied ciphertext.
        let mut target_options =
            SystemCredentialCipherOptions::new(&target_file, CredentialEnv::empty());
        target_options.keyring = Some(provider.clone());
        let target_cipher = SystemCredentialCipher::new(target_options);
        assert_eq!(target_cipher.decrypt(&encrypted).unwrap(), PLAIN);
    }

    #[test]
    fn prepare_server_storage_publishes_secret_for_unbound_directory() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("credentials.json");
        prepare_server_credential_storage(&file, &CredentialEnv::empty()).unwrap();
        let secret = dir.path().join("credential-secret");
        assert!(secret.is_file());
        assert!(is_encoded_key(&fs::read_to_string(&secret).unwrap()));
        // Bound (credential-source exists) directories are left untouched.
        let dir2 = TempDir::new().unwrap();
        fs::write(dir2.path().join("credential-source"), "os\n").unwrap();
        prepare_server_credential_storage(
            &dir2.path().join("credentials.json"),
            &CredentialEnv::empty(),
        )
        .unwrap();
        assert!(!dir2.path().join("credential-secret").exists());
        // Explicit managed secret skips preparation.
        let dir3 = TempDir::new().unwrap();
        prepare_server_credential_storage(
            &dir3.path().join("credentials.json"),
            &CredentialEnv::empty().with_secret("fixture-managed-secret"),
        )
        .unwrap();
        assert!(!dir3.path().join("credential-secret").exists());
    }

    #[test]
    fn generation_change_invalidates_cached_material() {
        let dir = TempDir::new().unwrap();
        let (store, provider) = memory_keyring();
        let cipher = cipher_for(&dir, CredentialEnv::empty(), Some(provider));
        cipher.initialize().unwrap();
        let first = cipher.encrypt("one").unwrap();
        fs::write(
            dir.path().join("credentials.json.recovery-generation"),
            Uuid::new_v4().to_string(),
        )
        .unwrap();
        // Simulate a key rotation while the cached material still points at the old key.
        let new_key = [9u8; 32];
        store
            .set(
                SYSTEM_SERVICE,
                &SystemKeyring::account_for(cipher.file_path()),
                &encode_key(&new_key),
            )
            .unwrap();
        let second = cipher.encrypt("two").unwrap();
        assert_ne!(first, second);
        assert!(second.contains(&key_fingerprint(&new_key)));
        assert!(matches!(
            cipher.decrypt(&first),
            Err(StorageError::SecureStorageUnavailable { .. })
        ));
    }

    #[test]
    fn locked_write_rejects_new_os_value_without_pin() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("credentials.json");
        let record: CredentialRecord = BTreeMap::from([(
            "token".to_string(),
            "enc:v2:os:630dcd2966c4336691125448:ABEiM0RVZneImaq7.XfFXZim6uMnsczfoxTy1VA.vO-IxzoVLjMYDKF1FPjnRU0vVtK_jPYZ".to_string(),
        )]);
        let error = write_credential_record_locked(&file, &record).unwrap_err();
        assert_eq!(
            error.code(),
            Some(crate::error::CREDENTIAL_SECURE_STORAGE_UNAVAILABLE_CODE)
        );
        // Existing on-disk os value is preserved without a pin.
        fs::write(dir.path().join("credential-source"), "os\n").unwrap();
        write_credential_record_locked(&file, &record).unwrap();
        fs::remove_file(dir.path().join("credential-source")).unwrap();
        write_credential_record_locked(&file, &record).unwrap();
    }

    #[test]
    fn automatic_reset_triggers_for_bound_missing_key_and_allows_relogin() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("credentials.json");
        let (_store, provider) = memory_keyring();
        fs::write(dir.path().join("credential-source"), "os\n").unwrap();
        fs::write(
            &file,
            "{\"token\":\"enc:v2:os:630dcd2966c4336691125448:AAAA.AAAA.AAAA\"}\n",
        )
        .unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_sink = events.clone();
        let mut options =
            SystemCredentialCipherOptions::new(&file, CredentialEnv::empty().with_secret(""));
        options.keyring = Some(provider);
        options.private_file_fallback = true;
        options.on_reset = Some(Arc::new(move |event: &CredentialStoreResetEvent| {
            events_sink
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(event.clone());
        }));
        let cipher = SystemCredentialCipher::new(options);
        // First use fails because the os-pinned store has no keyring entry.
        let error = cipher.encrypt("value").unwrap_err();
        assert_eq!(error_stage_of(&error), CredentialKeyFailureStage::Missing);
        let recorded = events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].status, ResetStatus::Reset);
        assert_eq!(recorded[0].cleared_entries, 1);
        assert!(recorded[0].backup_path.is_some());
        assert!(!dir.path().join("credential-source").exists());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{}\n");
        // Next login/re-login creates a fresh os key and works.
        let encrypted = cipher.encrypt("relogin").unwrap();
        assert!(encrypted.starts_with("enc:v2:os:"));
        assert_eq!(cipher.decrypt(&encrypted).unwrap(), "relogin");
        assert!(dir.path().join("credential-source").is_file());
    }

    fn error_stage_of(error: &StorageError) -> CredentialKeyFailureStage {
        match error {
            StorageError::SecureStorageUnavailable {
                diagnostic: Some(diagnostic),
                ..
            } => diagnostic.stage,
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn prepare_and_write_with_file_lock_helpers_compile() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("x.json");
        with_file_lock(&file, || Ok(())).unwrap();
        let _ = backup_corrupt_file(&file);
    }
}
