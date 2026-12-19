//! Local usage evidence for onboarding eligibility
//! (upstream `localUsageEvidence.ts`):
//!
//! 1. tasks-index projection (`listIndexTasks` with `includeDeleted: true`);
//! 2. agent session DB (`session` table has at least one row), resolved only
//!    through deterministic mirrors (env override / `~/` or absolute config
//!    value / default `~/.witcode/cli/db/db.sqlite`);
//! 3. legacy task snapshot directory (`{appConfigDir}/sessions` non-empty).
//!
//! "Cannot read" (non-ENOENT) errors are propagated so callers can conservatively
//! avoid onboarding; only ENOENT means "no evidence".

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use witcode_rpc::Error;
use witcode_storage::paths::{is_absolute_user_path, WitcodeEnv, WitcodePaths, DATA_ROOT_DIR_NAME};

/// Error raised by evidence probes. Mapped to a structured RPC error by callers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvidenceError {
    Io { path: PathBuf, message: String },
    Config { message: String },
    Sqlite { path: PathBuf, message: String },
}

impl fmt::Display for EvidenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EvidenceError::Io { path, message } => {
                write!(f, "I/O error at {}: {message}", path.display())
            }
            EvidenceError::Config { message } => write!(f, "Invalid session DB config: {message}"),
            EvidenceError::Sqlite { path, message } => {
                write!(f, "SQLite error at {}: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for EvidenceError {}

impl From<EvidenceError> for Error {
    fn from(error: EvidenceError) -> Self {
        Error::new(error.to_string())
    }
}

fn io_error(path: &Path, error: std::io::Error) -> EvidenceError {
    EvidenceError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    }
}

fn config_error(message: impl Into<String>) -> EvidenceError {
    EvidenceError::Config {
        message: message.into(),
    }
}

fn sqlite_error(path: &Path, error: impl fmt::Display) -> EvidenceError {
    EvidenceError::Sqlite {
        path: path.to_path_buf(),
        message: error.to_string(),
    }
}

/// Options for [`resolve_agent_session_db_path`].
#[derive(Debug, Clone)]
pub struct ResolveAgentSessionDbPathOptions {
    pub env: WitcodeEnv,
    pub home_dir: PathBuf,
    /// Defaults to `{home}/.witcode/cli/config.json`.
    pub user_config_path: Option<PathBuf>,
}

impl ResolveAgentSessionDbPathOptions {
    pub fn new(env: WitcodeEnv, home_dir: impl Into<PathBuf>) -> Self {
        Self {
            env,
            home_dir: home_dir.into(),
            user_config_path: None,
        }
    }

    pub fn from_paths(paths: &WitcodePaths) -> Self {
        Self::new(paths.env().clone(), paths.os_home_dir())
    }

    pub fn user_config_path(&self) -> PathBuf {
        self.user_config_path.clone().unwrap_or_else(|| {
            self.home_dir
                .join(DATA_ROOT_DIR_NAME)
                .join("cli")
                .join("config.json")
        })
    }
}

/// Mirrors the CLI `~/` expansion / absolute-path acceptance; relative paths are
/// workspace-cwd dependent and therefore "unknown" (`None`).
fn resolve_mirrored_session_db_path(path: &str, home_dir: &Path) -> Option<PathBuf> {
    if let Some(rest) = path.strip_prefix("~/") {
        return Some(home_dir.join(rest));
    }
    if is_absolute_user_path(path) {
        return Some(PathBuf::from(path));
    }
    None
}

/// Upstream `pickEnvSessionDbPath`. `WitcodeEnv` stores an ordered map where
/// `WITCODE_SESSION_DB_PATH` sorts after `WITCODE_SESSION_DB`, so the path alias wins
/// (the CLI adapter's later assignment order).
fn pick_env_session_db_path(env: &WitcodeEnv) -> Option<String> {
    env.get_trimmed("WITCODE_SESSION_DB_PATH")
        .or_else(|| env.get_trimmed("WITCODE_SESSION_DB"))
}

fn default_session_db_path(home_dir: &Path) -> PathBuf {
    home_dir
        .join(DATA_ROOT_DIR_NAME)
        .join("cli")
        .join("db")
        .join("db.sqlite")
}

/// Resolves the agent session DB path. `Ok(None)` means "cannot be mirrored"
/// (relative path / non-string override) and callers skip this evidence source.
pub async fn resolve_agent_session_db_path(
    options: &ResolveAgentSessionDbPathOptions,
) -> Result<Option<PathBuf>, EvidenceError> {
    if let Some(from_env) = pick_env_session_db_path(&options.env) {
        return Ok(resolve_mirrored_session_db_path(
            &from_env,
            &options.home_dir,
        ));
    }

    let config_path = options.user_config_path();
    let bytes = match tokio::fs::read(&config_path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Some(default_session_db_path(&options.home_dir)));
        }
        Err(error) => return Err(io_error(&config_path, error)),
    };
    let text = String::from_utf8_lossy(&bytes);
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|error| config_error(format!("invalid JSON: {error}")))?;
    match parsed {
        Value::Null => Err(config_error(
            "cannot read properties of null (reading 'storage')",
        )),
        Value::Object(object) => {
            let configured = match object.get("storage") {
                Some(Value::Object(storage)) => match storage.get("sessionDbPath") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(text)) => {
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed.to_string())
                        }
                    }
                    Some(_) => {
                        return Err(config_error("storage.sessionDbPath.trim is not a function"));
                    }
                },
                _ => None,
            };
            match configured {
                Some(configured) => Ok(resolve_mirrored_session_db_path(
                    &configured,
                    &options.home_dir,
                )),
                None => Ok(Some(default_session_db_path(&options.home_dir))),
            }
        }
        _ => Ok(Some(default_session_db_path(&options.home_dir))),
    }
}

/// Read-only check that the SQLite `session` table exists and has at least one
/// row. Missing DB file = no sessions = `false`; other errors propagate.
pub fn has_any_agent_session_row(db_path: &Path) -> Result<bool, EvidenceError> {
    match std::fs::metadata(db_path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(io_error(db_path, error)),
    }
    let connection = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| sqlite_error(db_path, error))?;
    let result = (|| -> Result<bool, EvidenceError> {
        connection
            .busy_timeout(Duration::from_millis(2000))
            .map_err(|error| sqlite_error(db_path, error))?;
        let has_table: Option<i64> = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session')",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| sqlite_error(db_path, error))?;
        if has_table.unwrap_or(0) == 0 {
            return Ok(false);
        }
        let row: Option<i64> = connection
            .query_row("SELECT 1 FROM session LIMIT 1", [], |row| row.get(0))
            .optional()
            .map_err(|error| sqlite_error(db_path, error))?;
        Ok(row.is_some())
    })();
    drop(connection);
    result
}

/// `readdir(dir).length > 0`; only ENOENT is treated as empty.
pub fn has_dir_entry(dir: &Path) -> Result<bool, EvidenceError> {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => Ok(entries.next().is_some()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error(dir, error)),
    }
}

/// Boxed future used by evidence callbacks.
pub type EvidenceBoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

pub type ListIndexTasksFn =
    Arc<dyn Fn() -> EvidenceBoxFuture<Result<Vec<Value>, Error>> + Send + Sync>;

pub type AgentSessionRowCheckFn =
    Arc<dyn Fn() -> EvidenceBoxFuture<Result<bool, EvidenceError>> + Send + Sync>;

pub type ResolveLegacyTaskSessionsDirFn = Arc<dyn Fn() -> PathBuf + Send + Sync>;

/// Options for [`create_has_existing_local_task`].
pub struct ExistingLocalTaskEvidenceOptions {
    /// Device-global task index query; must include deleted (tombstone) tasks.
    pub list_index_tasks: ListIndexTasksFn,
    /// Agent session DB row probe (lazily combines resolve + row check).
    pub has_agent_session_row: AgentSessionRowCheckFn,
    /// Legacy snapshot directory (`{appConfigDir}/sessions`), resolved lazily.
    pub resolve_legacy_task_sessions_dir: ResolveLegacyTaskSessionsDirFn,
}

/// Builds the `hasExistingLocalTask` callback consumed by
/// [`crate::onboarding::OnboardingRecordServiceOptions`].
pub fn create_has_existing_local_task(
    options: ExistingLocalTaskEvidenceOptions,
) -> Arc<dyn Fn() -> EvidenceBoxFuture<Result<bool, Error>> + Send + Sync> {
    Arc::new(move || {
        let list_index_tasks = Arc::clone(&options.list_index_tasks);
        let has_agent_session_row = Arc::clone(&options.has_agent_session_row);
        let resolve_legacy_task_sessions_dir =
            Arc::clone(&options.resolve_legacy_task_sessions_dir);
        Box::pin(async move {
            if !(list_index_tasks)().await?.is_empty() {
                return Ok(true);
            }
            if (has_agent_session_row)().await? {
                return Ok(true);
            }
            let legacy_dir = resolve_legacy_task_sessions_dir();
            has_dir_entry(&legacy_dir).map_err(Error::from)
        })
    })
}

/// Convenience builder for the agent session DB evidence probe when the Host
/// provides an env snapshot and home directory (no injection of config file).
pub fn agent_session_row_check(
    env: WitcodeEnv,
    home_dir: impl Into<PathBuf>,
) -> AgentSessionRowCheckFn {
    let options = ResolveAgentSessionDbPathOptions::new(env, home_dir);
    Arc::new(move || {
        let options = options.clone();
        Box::pin(async move {
            match resolve_agent_session_db_path(&options).await? {
                Some(db_path) => {
                    let has_row = has_any_agent_session_row(&db_path)?;
                    tracing::debug!(
                        target: "witcode_settings::onboarding",
                        "onboarding agent session evidence queried (hasRow={has_row})"
                    );
                    Ok(has_row)
                }
                None => {
                    tracing::debug!(
                        target: "witcode_settings::onboarding",
                        "onboarding session evidence skipped: session DB path cannot be mirrored"
                    );
                    Ok(false)
                }
            }
        })
    })
}
