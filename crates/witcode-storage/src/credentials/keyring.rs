use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use super::format::SYSTEM_SERVICE;
use crate::paths::resolve_lexical_path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretStoreError {
    pub message: String,
    pub code: Option<String>,
    pub os_code: Option<u32>,
}

impl SecretStoreError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            os_code: None,
        }
    }
}

/// Raw OS credential store abstraction. Entries are addressed by `(service, account)`.
pub trait SecretStore: Send + Sync {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, SecretStoreError>;
    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), SecretStoreError>;
    fn delete(&self, service: &str, account: &str) -> Result<(), SecretStoreError>;
}

/// Keyring abstraction scoped to a credential file path (upstream keyring entry account).
pub trait KeyringProvider: Send + Sync {
    fn get(&self, file_path: &Path) -> Result<Option<String>, SecretStoreError>;
    fn set(&self, file_path: &Path, value: &str) -> Result<(), SecretStoreError>;
    fn delete(&self, file_path: &Path) -> Result<(), SecretStoreError>;
}

/// Thread-safe in-memory secret store used by tests and as an injectable backend.
#[derive(Default)]
pub struct InMemorySecretStore {
    entries: Mutex<HashMap<(String, String), String>>,
}

impl InMemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot_keys(&self) -> Vec<(String, String)> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut keys = entries.keys().cloned().collect::<Vec<_>>();
        keys.sort();
        keys
    }

    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

impl std::fmt::Debug for InMemorySecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InMemorySecretStore(<redacted>)")
    }
}

impl SecretStore for InMemorySecretStore {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, SecretStoreError> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(entries
            .get(&(service.to_string(), account.to_string()))
            .cloned())
    }

    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), SecretStoreError> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.insert(
            (service.to_string(), account.to_string()),
            value.to_string(),
        );
        Ok(())
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), SecretStoreError> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if entries
            .remove(&(service.to_string(), account.to_string()))
            .is_some()
        {
            Ok(())
        } else {
            Err(SecretStoreError {
                message: "No matching entry found in secure storage".to_string(),
                code: Some("NoEntry".to_string()),
                os_code: None,
            })
        }
    }
}

/// Fallback backend for platforms without a native keyring implementation in this crate.
#[derive(Debug, Default)]
pub struct UnavailableSecretStore;

impl SecretStore for UnavailableSecretStore {
    fn get(&self, _service: &str, _account: &str) -> Result<Option<String>, SecretStoreError> {
        Err(SecretStoreError::new(
            "system credential storage backend is not available on this platform",
        ))
    }

    fn set(&self, _service: &str, _account: &str, _value: &str) -> Result<(), SecretStoreError> {
        Err(SecretStoreError::new(
            "system credential storage backend is not available on this platform",
        ))
    }

    fn delete(&self, _service: &str, _account: &str) -> Result<(), SecretStoreError> {
        Err(SecretStoreError::new(
            "system credential storage backend is not available on this platform",
        ))
    }
}

/// Keyring provider backed by a `SecretStore`; account = sha256(resolve(filePath)).hex.
pub struct SystemKeyring {
    store: Arc<dyn SecretStore>,
    service: String,
}

impl std::fmt::Debug for SystemKeyring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemKeyring")
            .field("service", &self.service)
            .finish()
    }
}

impl SystemKeyring {
    pub fn with_store(store: Arc<dyn SecretStore>) -> Self {
        Self {
            store,
            service: SYSTEM_SERVICE.to_string(),
        }
    }

    pub fn with_service(store: Arc<dyn SecretStore>, service: impl Into<String>) -> Self {
        Self {
            store,
            service: service.into(),
        }
    }

    pub fn system_default() -> Self {
        #[cfg(windows)]
        {
            Self::with_store(Arc::new(WindowsCredentialStore::new()))
        }
        #[cfg(not(windows))]
        {
            Self::with_store(Arc::new(UnavailableSecretStore))
        }
    }

    pub fn service(&self) -> &str {
        &self.service
    }

    pub fn account_for(file_path: &Path) -> String {
        let resolved = resolve_lexical_path(file_path);
        let mut hasher = Sha256::new();
        hasher.update(resolved.to_string_lossy().as_bytes());
        crate::hex::encode(&hasher.finalize())
    }

    fn account(file_path: &Path) -> String {
        Self::account_for(file_path)
    }
}

impl KeyringProvider for SystemKeyring {
    fn get(&self, file_path: &Path) -> Result<Option<String>, SecretStoreError> {
        self.store.get(&self.service, &Self::account(file_path))
    }

    fn set(&self, file_path: &Path, value: &str) -> Result<(), SecretStoreError> {
        self.store
            .set(&self.service, &Self::account(file_path), value)
    }

    fn delete(&self, file_path: &Path) -> Result<(), SecretStoreError> {
        self.store.delete(&self.service, &Self::account(file_path))
    }
}

#[cfg(windows)]
mod windows_store {
    use super::{SecretStore, SecretStoreError};
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_ENTERPRISE,
        CRED_TYPE_GENERIC,
    };

    const ERROR_NOT_FOUND: u32 = 1168;

    #[derive(Debug, Default)]
    pub struct WindowsCredentialStore;

    impl WindowsCredentialStore {
        pub fn new() -> Self {
            Self
        }
    }

    fn wide_with_nul(value: &str) -> Result<Vec<u16>, SecretStoreError> {
        if value.contains('\0') {
            return Err(SecretStoreError::new("credential string contains NUL"));
        }
        let mut wide: Vec<u16> = value.encode_utf16().collect();
        wide.push(0);
        Ok(wide)
    }

    fn target_name(account: &str, service: &str) -> String {
        format!("{account}.{service}")
    }

    fn os_error(code: u32) -> SecretStoreError {
        if code == ERROR_NOT_FOUND {
            return SecretStoreError {
                message: "No matching entry found in secure storage".to_string(),
                code: Some("NoEntry".to_string()),
                os_code: Some(code),
            };
        }
        SecretStoreError {
            message: format!("Windows error code {code}"),
            code: None,
            os_code: Some(code),
        }
    }

    fn last_error() -> u32 {
        unsafe { GetLastError() }
    }

    unsafe fn read_password(credential: *const CREDENTIALW) -> Result<String, SecretStoreError> {
        let credential = &*credential;
        let size = credential.CredentialBlobSize as usize;
        if size == 0 {
            return Ok(String::new());
        }
        if credential.CredentialBlob.is_null() || !size.is_multiple_of(2) {
            return Err(SecretStoreError::new("credential blob is not valid UTF-16"));
        }
        let bytes = std::slice::from_raw_parts(credential.CredentialBlob, size);
        let (pairs, _) = bytes.as_chunks::<2>();
        let units = pairs
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect::<Vec<u16>>();
        String::from_utf16(&units)
            .map_err(|_| SecretStoreError::new("credential blob is not valid UTF-16"))
    }

    impl SecretStore for WindowsCredentialStore {
        fn get(&self, service: &str, account: &str) -> Result<Option<String>, SecretStoreError> {
            let target = wide_with_nul(&target_name(account, service))?;
            let mut credential: *mut CREDENTIALW = null_mut();
            let ok = unsafe {
                CredReadW(
                    target.as_ptr(),
                    CRED_TYPE_GENERIC,
                    0,
                    &mut credential as *mut *mut CREDENTIALW,
                )
            };
            if ok == 0 {
                let code = last_error();
                if code == ERROR_NOT_FOUND {
                    return Ok(None);
                }
                return Err(os_error(code));
            }
            let result = if credential.is_null() {
                Err(SecretStoreError::new(
                    "CredReadW returned a null credential",
                ))
            } else {
                unsafe { read_password(credential) }
            };
            if !credential.is_null() {
                unsafe { CredFree(credential as *mut c_void) };
            }
            result.map(Some)
        }

        fn set(&self, service: &str, account: &str, value: &str) -> Result<(), SecretStoreError> {
            let mut target = wide_with_nul(&target_name(account, service))?;
            let mut username = wide_with_nul(account)?;
            if value.contains('\0') {
                return Err(SecretStoreError::new("credential value contains NUL"));
            }
            let units: Vec<u16> = value.encode_utf16().collect();
            let mut blob: Vec<u8> = Vec::with_capacity(units.len() * 2);
            for unit in units {
                blob.extend_from_slice(&unit.to_le_bytes());
            }
            let credential = CREDENTIALW {
                Flags: 0,
                Type: CRED_TYPE_GENERIC,
                TargetName: target.as_mut_ptr(),
                Comment: null_mut(),
                LastWritten: windows_sys::Win32::Foundation::FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                },
                CredentialBlobSize: blob.len() as u32,
                CredentialBlob: blob.as_mut_ptr(),
                Persist: CRED_PERSIST_ENTERPRISE,
                AttributeCount: 0,
                Attributes: null_mut(),
                TargetAlias: null_mut(),
                UserName: username.as_mut_ptr(),
            };
            let _ = &mut blob;
            let ok = unsafe { CredWriteW(&credential as *const CREDENTIALW, 0) };
            if ok == 0 {
                return Err(os_error(last_error()));
            }
            Ok(())
        }

        fn delete(&self, service: &str, account: &str) -> Result<(), SecretStoreError> {
            let target = wide_with_nul(&target_name(account, service))?;
            let ok = unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) };
            if ok == 0 {
                return Err(os_error(last_error()));
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
pub use windows_store::WindowsCredentialStore;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_keyring_maps_account_and_roundtrips() {
        let store = Arc::new(InMemorySecretStore::new());
        let keyring = SystemKeyring::with_store(store.clone());
        let file = Path::new("fixture/credentials.json");
        assert!(keyring.get(file).unwrap().is_none());
        keyring.set(file, "encoded-key-value").unwrap();
        assert_eq!(
            keyring.get(file).unwrap().as_deref(),
            Some("encoded-key-value")
        );
        let account = SystemKeyring::account_for(file);
        assert_eq!(account.len(), 64);
        assert!(account.bytes().all(|b| b.is_ascii_hexdigit()));
        let keys = store.snapshot_keys();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].0, SYSTEM_SERVICE);
        assert_eq!(keys[0].1, account);
        keyring.delete(file).unwrap();
        assert!(keyring.get(file).unwrap().is_none());
        assert!(keyring.delete(file).is_err());
    }

    #[test]
    fn unavailable_store_returns_error() {
        let keyring = SystemKeyring::with_store(Arc::new(UnavailableSecretStore));
        let error = keyring.get(Path::new("x")).unwrap_err();
        assert!(error.message.contains("not available"));
    }
}
