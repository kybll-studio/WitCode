//! Error mapping from storage failures to structured RPC errors.

use std::path::Path;

use serde_json::json;
use witcode_rpc::Error;
use witcode_storage::error::{
    StorageError, CREDENTIAL_DECRYPT_ERROR_CODE, CREDENTIAL_SECURE_STORAGE_UNAVAILABLE_CODE,
    CREDENTIAL_STORE_CHANGED_CODE, DATA_BASE_DIR_FORBIDDEN_WINDOWS_INSTALL_DIR_CODE,
    DATA_BASE_DIR_MIGRATION_CORRUPT_ERROR_CODE, DATA_BASE_DIR_MIGRATION_SYMLINK_ERROR_CODE,
    DATA_BASE_DIR_MIGRATION_UNVERIFIED_ERROR_CODE, WITCODE_FILE_LOCK_TIMEOUT_ERROR_CODE,
};

/// Result alias used by service methods.
pub type ServiceResult<T> = Result<T, Error>;

/// Structured `feature_disabled` error kind (upstream credential recovery rejection).
pub fn feature_disabled(message: impl Into<String>) -> Error {
    Error::new(message).with_kind("feature_disabled")
}

/// Structured invalid argument error (mirrors an upstream thrown `Error`).
pub fn invalid_argument(message: impl Into<String>) -> Error {
    Error::new(message)
}

/// Build a data-directory migration error with the upstream wire code.
pub fn migration_error(code: &'static str, message: impl Into<String>) -> Error {
    Error::new(format!("{code}: {}", message.into())).with_code(code)
}

pub fn migration_unverified(message: impl Into<String>) -> Error {
    migration_error(
        DATA_BASE_DIR_MIGRATION_UNVERIFIED_ERROR_CODE,
        format!(
            "Data directory migration could not be verified: {}",
            message.into()
        ),
    )
}

pub fn migration_symlink(message: impl Into<String>) -> Error {
    migration_error(DATA_BASE_DIR_MIGRATION_SYMLINK_ERROR_CODE, message.into())
}

pub fn migration_corrupt(message: impl Into<String>) -> Error {
    migration_error(DATA_BASE_DIR_MIGRATION_CORRUPT_ERROR_CODE, message.into())
}

/// Converts a [`StorageError`] into a [`witcode_rpc::Error`], preserving upstream codes.
pub fn storage_error(error: StorageError) -> Error {
    match error {
        StorageError::LockTimeout {
            ref file_path,
            waited_ms,
            ..
        } => Error::new(format!(
            "timed out after {waited_ms}ms waiting for the WitCode file lock: {}",
            file_path.display()
        ))
        .with_code(WITCODE_FILE_LOCK_TIMEOUT_ERROR_CODE),
        StorageError::ForbiddenDataBaseDir { forbidden_dir, .. } => Error::new(format!(
            "{DATA_BASE_DIR_FORBIDDEN_WINDOWS_INSTALL_DIR_CODE}: {}",
            forbidden_dir.display()
        ))
        .with_code(DATA_BASE_DIR_FORBIDDEN_WINDOWS_INSTALL_DIR_CODE),
        StorageError::CredentialDecryptFailed => {
            Error::new(error.to_string()).with_code(CREDENTIAL_DECRYPT_ERROR_CODE)
        }
        StorageError::CredentialStoreChanged => {
            Error::new(error.to_string()).with_code(CREDENTIAL_STORE_CHANGED_CODE)
        }
        StorageError::SecureStorageUnavailable { ref diagnostic, .. } => {
            let mut mapped =
                Error::new(error.to_string()).with_code(CREDENTIAL_SECURE_STORAGE_UNAVAILABLE_CODE);
            if let Some(diagnostic) = diagnostic {
                mapped = mapped.with_data(json!({
                    "diagnostic": {
                        "stage": diagnostic.stage.as_str(),
                        "errorCode": diagnostic.error_code,
                        "osCode": diagnostic.os_code,
                    }
                }));
            }
            mapped
        }
        StorageError::CorruptCredentialRecord { path, .. } => Error::new(format!(
            "WitCode credentials are corrupt: {}",
            path.display()
        )),
        other => Error::new(other.to_string()),
    }
}

/// Credential-specific mapping: corrupt records use the upstream service message.
pub fn credential_storage_error(error: StorageError) -> Error {
    match error {
        StorageError::CorruptCredentialRecord { path, .. } => Error::new(format!(
            "WitCode credentials are corrupt: {}",
            path.display()
        )),
        StorageError::Io { ref path, .. } => Error::new(format!(
            "Unable to read WitCode credentials: {}",
            path.display()
        )),
        other => storage_error(other),
    }
}

/// Formats a user-visible path like Node's path string.
pub fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
