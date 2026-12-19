use std::path::PathBuf;

use thiserror::Error;

/// Upstream shared error codes (packages/shared/src/errors.ts, oauth.ts, settings-errors.ts).
pub const WITCODE_FILE_LOCK_TIMEOUT_ERROR_CODE: &str = "WITCODE_FILE_LOCK_TIMEOUT";
pub const CREDENTIAL_SECURE_STORAGE_UNAVAILABLE_CODE: &str =
    "CREDENTIAL_SECURE_STORAGE_UNAVAILABLE";
pub const CREDENTIAL_DECRYPT_ERROR_CODE: &str = "WITCODE_CREDENTIAL_DECRYPT_FAILED";
pub const CREDENTIAL_STORE_CHANGED_CODE: &str = "WITCODE_CREDENTIAL_STORE_CHANGED";
pub const DATA_BASE_DIR_FORBIDDEN_WINDOWS_INSTALL_DIR_CODE: &str =
    "DATA_BASE_DIR_FORBIDDEN_WINDOWS_INSTALL_DIR";
pub const DATA_BASE_DIR_MIGRATION_CORRUPT_ERROR_CODE: &str = "DATA_BASE_DIR_MIGRATION_CORRUPT";
pub const DATA_BASE_DIR_MIGRATION_SYMLINK_ERROR_CODE: &str = "DATA_BASE_DIR_MIGRATION_SYMLINK";
pub const DATA_BASE_DIR_MIGRATION_UNVERIFIED_ERROR_CODE: &str =
    "DATA_BASE_DIR_MIGRATION_UNVERIFIED";

pub const CREDENTIAL_DECRYPT_ERROR_PREFIX: &str = "凭据解密失败：";

/// Classification mirroring `@witcode/shared` `databaseStartupErrorCodeSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DatabaseStartupErrorCode {
    StorageFull,
    PermissionDenied,
    IoError,
    OutOfMemory,
    Corrupt,
    OpenFailed,
    LockTimeout,
    ChecksumMismatch,
    SqlFailed,
    StartupStatusTimeout,
    TransportClosed,
    UnsupportedRuntime,
}

impl DatabaseStartupErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StorageFull => "storage_full",
            Self::PermissionDenied => "permission_denied",
            Self::IoError => "io_error",
            Self::OutOfMemory => "out_of_memory",
            Self::Corrupt => "corrupt",
            Self::OpenFailed => "open_failed",
            Self::LockTimeout => "lock_timeout",
            Self::ChecksumMismatch => "checksum_mismatch",
            Self::SqlFailed => "sql_failed",
            Self::StartupStatusTimeout => "startup_status_timeout",
            Self::TransportClosed => "transport_closed",
            Self::UnsupportedRuntime => "unsupported_runtime",
        }
    }

    pub fn from_rusqlite(error: &rusqlite::Error) -> Self {
        use rusqlite::ErrorCode;
        let code = match error {
            rusqlite::Error::SqliteFailure(err, _) => Some(err.code),
            _ => None,
        };
        match code {
            Some(ErrorCode::DiskFull) => Self::StorageFull,
            Some(ErrorCode::PermissionDenied) | Some(ErrorCode::ReadOnly) => Self::PermissionDenied,
            Some(ErrorCode::SystemIoFailure) => Self::IoError,
            Some(ErrorCode::OutOfMemory) => Self::OutOfMemory,
            Some(ErrorCode::DatabaseCorrupt) | Some(ErrorCode::NotADatabase) => Self::Corrupt,
            Some(ErrorCode::CannotOpen) => Self::OpenFailed,
            Some(ErrorCode::DatabaseBusy) | Some(ErrorCode::DatabaseLocked) => Self::LockTimeout,
            _ => Self::SqlFailed,
        }
    }

    pub fn from_io(error: &std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            std::io::ErrorKind::OutOfMemory => Self::OutOfMemory,
            _ => match error.raw_os_error() {
                Some(28) => Self::StorageFull,                      // ENOSPC (POSIX)
                Some(122) => Self::StorageFull,                     // ERROR_DISK_FULL (Windows)
                Some(112) => Self::StorageFull, // ERROR_DISK_FULL (Windows, older alias)
                Some(39) if cfg!(unix) => Self::StorageFull, // EDQUOT (Linux)
                Some(5) if cfg!(windows) => Self::PermissionDenied, // ERROR_ACCESS_DENIED
                _ => Self::IoError,
            },
        }
    }
}

/// Stage names matching upstream `CredentialKeyFailureStage` (fixed set, safe to log).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CredentialKeyFailureStage {
    Config,
    Source,
    File,
    Managed,
    Load,
    Read,
    Create,
    Verify,
    Missing,
    Invalid,
    Pin,
    Fallback,
    Lock,
}

impl CredentialKeyFailureStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Source => "source",
            Self::File => "file",
            Self::Managed => "managed",
            Self::Load => "load",
            Self::Read => "read",
            Self::Create => "create",
            Self::Verify => "verify",
            Self::Missing => "missing",
            Self::Invalid => "invalid",
            Self::Pin => "pin",
            Self::Fallback => "fallback",
            Self::Lock => "lock",
        }
    }

    pub const fn triggers_bound_reset(self) -> bool {
        matches!(
            self,
            Self::Read | Self::Missing | Self::Invalid | Self::Managed
        )
    }
}

/// Controlled diagnostic: only fixed-format codes; never contains keys, credential values or paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialKeyFailureDiagnostic {
    pub stage: CredentialKeyFailureStage,
    pub error_code: Option<String>,
    pub os_code: Option<u32>,
}

impl CredentialKeyFailureDiagnostic {
    pub fn new(stage: CredentialKeyFailureStage) -> Self {
        Self {
            stage,
            error_code: None,
            os_code: None,
        }
    }
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("JSON error at {path}: {message}")]
    Json { path: PathBuf, message: String },

    #[error("config file {path} is unreadable: {message}")]
    JsonObjectFileUnreadable { path: PathBuf, message: String },

    #[error("timed out after {waited_ms}ms waiting for the WitCode file lock: {lock_path}")]
    LockTimeout {
        file_path: PathBuf,
        lock_path: PathBuf,
        waited_ms: u64,
    },

    #[error("data base directory is forbidden (matches Windows app install dir {forbidden_dir})")]
    ForbiddenDataBaseDir {
        target: PathBuf,
        forbidden_dir: PathBuf,
    },

    #[error("unable to resolve user home directory")]
    HomeDirUnavailable,

    #[error("WITCODE_CREDENTIALS_FILE must be an absolute file path")]
    InvalidCredentialsFileEnv { value: String },

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("migration checksum mismatch: {migration_id}")]
    MigrationChecksumMismatch { migration_id: String },

    #[error("invalid migration definition: {message}")]
    InvalidMigration { message: String },

    #[error("SQLite migration {migration_id:?} failed for {db_path}: {message}")]
    MigrationFailed {
        db_path: PathBuf,
        kind: DatabaseStartupErrorCode,
        migration_id: Option<String>,
        message: String,
    },

    #[error("task storage corrupt: {0}")]
    CorruptStorage(String),

    #[error("{}Invalid encrypted credential", CREDENTIAL_DECRYPT_ERROR_PREFIX)]
    CredentialDecryptFailed,

    #[error("Credential store changed; retry with the current store")]
    CredentialStoreChanged,

    #[error("System credential storage is unavailable. Unlock the OS credential store and restart to retry; headless servers require Secret Service, WITCODE_CREDENTIAL_SECRET, or a readable WITCODE_CREDENTIAL_SECRET_FILE of 32–4096 bytes. Do not configure both managed secret sources.{detail}")]
    SecureStorageUnavailable {
        diagnostic: Option<CredentialKeyFailureDiagnostic>,
        detail: String,
    },

    #[error("Shared WitCode credentials are corrupt: {}{}", path.display(), backup_suffix(.backup_path))]
    CorruptCredentialRecord {
        path: PathBuf,
        backup_path: Option<PathBuf>,
    },

    #[error("invalid credential record: {message}")]
    InvalidCredentialRecord { message: String },

    #[error("credential key must not be empty")]
    EmptyCredentialKey,

    #[error("credential value must not be empty")]
    EmptyCredentialValue,

    #[error("invalid credential recovery fingerprint")]
    InvalidRecoveryFingerprint,

    #[error("invalid data directory migration receipt: {message}")]
    InvalidMigrationReceipt { message: String },
}

fn backup_suffix(backup: &Option<PathBuf>) -> String {
    match backup {
        Some(path) => format!(". Backup: {}", path.display()),
        None => String::new(),
    }
}

impl StorageError {
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    pub fn json(path: impl Into<PathBuf>, message: impl Into<String>) -> Self {
        Self::Json {
            path: path.into(),
            message: message.into(),
        }
    }

    /// Upstream error code string for API boundaries (RPC error code mapping).
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::LockTimeout { .. } => Some(WITCODE_FILE_LOCK_TIMEOUT_ERROR_CODE),
            Self::ForbiddenDataBaseDir { .. } => {
                Some(DATA_BASE_DIR_FORBIDDEN_WINDOWS_INSTALL_DIR_CODE)
            }
            Self::CredentialDecryptFailed => Some(CREDENTIAL_DECRYPT_ERROR_CODE),
            Self::CredentialStoreChanged => Some(CREDENTIAL_STORE_CHANGED_CODE),
            Self::SecureStorageUnavailable { .. } => {
                Some(CREDENTIAL_SECURE_STORAGE_UNAVAILABLE_CODE)
            }
            Self::MigrationChecksumMismatch { .. } => Some("checksum_mismatch"),
            Self::MigrationFailed { kind, .. } => Some(kind.as_str()),
            _ => None,
        }
    }

    pub fn is_credential_decrypt_error(&self) -> bool {
        matches!(self, Self::CredentialDecryptFailed)
    }
}

pub type Result<T, E = StorageError> = std::result::Result<T, E>;
