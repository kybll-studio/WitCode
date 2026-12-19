use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{Result, StorageError};

/// WitCode environment variables. These replaced the legacy environment
/// variable names outright: the legacy names are no longer read, and there is
/// no runtime fallback to the old data root.
pub const WITCODE_DATA_BASE_DIR_ENV: &str = "WITCODE_DATA_BASE_DIR";
pub const WITCODE_CREDENTIALS_FILE_ENV: &str = "WITCODE_CREDENTIALS_FILE";
pub const WITCODE_WINDOWS_APP_INSTALL_DIR_ENV: &str = "WITCODE_WINDOWS_APP_INSTALL_DIR";
pub const WITCODE_DESKTOP_HOME_DIR_ENV: &str = "WITCODE_DESKTOP_HOME_DIR";
pub const WITCODE_SESSION_DB_PATH_ENV: &str = "WITCODE_SESSION_DB_PATH";
pub const WITCODE_SESSION_DB_ENV: &str = "WITCODE_SESSION_DB";

/// Directory name (under the data base dir) holding WitCode user state.
pub const DATA_ROOT_DIR_NAME: &str = ".witcode";

pub const TASKS_INDEX_FILE: &str = "tasks-index.sqlite";
pub const TASKS_INDEX_SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];
pub const DEFAULT_SESSION_DB_RELATIVE: &str = ".witcode/cli/db/db.sqlite";

/// Snapshot of environment variables with upstream-compatible lookups.
///
/// Upstream `readEnvValue` first reads the exact key and then falls back to a
/// case-insensitive scan of all environment keys (Windows environment variables
/// are case-insensitive).
#[derive(Debug, Clone, Default)]
pub struct WitcodeEnv {
    vars: BTreeMap<String, String>,
}

impl WitcodeEnv {
    pub fn from_process() -> Self {
        Self::from_pairs(std::env::vars())
    }

    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut vars = BTreeMap::new();
        for (k, v) in pairs {
            vars.insert(k.into(), v.into());
        }
        Self { vars }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        if let Some(value) = self.vars.get(key) {
            return Some(value.as_str());
        }
        let lower = key.to_ascii_lowercase();
        self.vars
            .iter()
            .find(|(candidate, _)| candidate.to_ascii_lowercase() == lower)
            .map(|(_, value)| value.as_str())
    }

    pub fn get_trimmed(&self, key: &str) -> Option<String> {
        self.get(key)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    }

    pub fn get_raw_trimmed(&self, key: &str) -> Option<String> {
        self.get(key).map(str::trim).map(ToOwned::to_owned)
    }

    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.vars.insert(key.into(), value.into());
    }

    pub fn remove(&mut self, key: &str) {
        self.vars.remove(key);
    }
}

pub fn current_platform_node_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

/// Node `os.homedir()`-like lookup from an environment snapshot, with a system fallback.
pub fn system_home_dir() -> Result<PathBuf> {
    if cfg!(windows) {
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            if !profile.is_empty() {
                return Ok(PathBuf::from(profile));
            }
        }
        let drive = std::env::var_os("HOMEDRIVE");
        let path = std::env::var_os("HOMEPATH");
        if let (Some(drive), Some(path)) = (drive, path) {
            if !drive.is_empty() && !path.is_empty() {
                return Ok(PathBuf::from(drive).join(path));
            }
        }
    } else if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return Ok(PathBuf::from(home));
        }
    }
    Err(StorageError::HomeDirUnavailable)
}

fn env_home(env: &WitcodeEnv) -> Option<PathBuf> {
    env.get_trimmed("HOME")
        .or_else(|| env.get_trimmed("USERPROFILE"))
        .map(PathBuf::from)
}

fn platform_os_home(env: &WitcodeEnv, system_home: &Path) -> PathBuf {
    // Node os.homedir(): Windows uses USERPROFILE, POSIX uses HOME.
    let candidate = if cfg!(windows) {
        env.get_trimmed("USERPROFILE")
            .or_else(|| env.get_trimmed("HOME"))
    } else {
        env.get_trimmed("HOME")
            .or_else(|| env.get_trimmed("USERPROFILE"))
    };
    candidate
        .map(PathBuf::from)
        .unwrap_or_else(|| system_home.to_path_buf())
}

fn normalize_win32(path: &str) -> String {
    let trimmed = path.trim();
    let replaced = trimmed.replace('/', "\\");
    // Detect root: drive letter (`C:\...`) or UNC (`\\server\share`).
    let (prefix, rest) = if replaced.len() >= 2 && replaced.as_bytes()[1] == b':' {
        let drive = replaced[..2].to_ascii_uppercase();
        let rest = replaced[2..].trim_start_matches('\\');
        (format!("{drive}\\"), rest.to_string())
    } else if let Some(unc) = replaced.strip_prefix("\\\\") {
        let mut parts = unc.split('\\');
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        let rest = parts.collect::<Vec<_>>().join("\\");
        (format!("\\\\{server}\\{share}\\"), rest)
    } else {
        (String::new(), replaced.clone())
    };

    let mut stack: Vec<String> = Vec::new();
    for part in rest.split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other.to_string()),
        }
    }
    let joined = stack.join("\\");
    if prefix.is_empty() {
        joined.to_ascii_lowercase()
    } else if joined.is_empty() {
        prefix.trim_end_matches('\\').to_ascii_lowercase()
    } else if prefix.ends_with('\\') {
        format!("{prefix}{joined}").to_ascii_lowercase()
    } else {
        format!("{prefix}\\{joined}").to_ascii_lowercase()
    }
}

fn windows_comparable_path(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = normalize_win32(trimmed);
    if normalized.is_empty() {
        return None;
    }
    // Relative paths: Node win32.resolve resolves against the current working directory.
    let is_absolute = normalized.starts_with("\\\\")
        || normalized.as_bytes().get(1) == Some(&b':')
        || normalized.starts_with('\\');
    if is_absolute {
        return Some(normalized);
    }
    let cwd = std::env::current_dir().ok()?;
    let cwd = normalize_win32(&cwd.to_string_lossy());
    Some(normalize_win32(&format!("{cwd}\\{normalized}")))
}

fn is_windows_path_equal_or_inside(path: &str, root: &str) -> bool {
    let (Some(path), Some(root)) = (windows_comparable_path(path), windows_comparable_path(root))
    else {
        return false;
    };
    path == root || path.starts_with(&format!("{root}\\"))
}

/// Validate `target_base_dir` the same way as upstream `validateDataBaseDirTarget`.
pub fn validate_data_base_dir_target_with(
    target_base_dir: &Path,
    platform: &str,
    env: &WitcodeEnv,
    app_install_dir: Option<&Path>,
) -> Result<()> {
    if platform != "win32" {
        return Ok(());
    }
    let target = target_base_dir.to_string_lossy();
    let mut candidates: Vec<String> = Vec::new();
    let mut push_candidate = |candidate: Option<String>| {
        if let Some(candidate) = candidate {
            if !candidate.trim().is_empty() {
                candidates.push(candidate);
            }
        }
    };
    push_candidate(app_install_dir.map(|p| p.to_string_lossy().into_owned()));
    push_candidate(env.get_trimmed(WITCODE_WINDOWS_APP_INSTALL_DIR_ENV));
    let join_app = |base: Option<String>, name: &str| {
        base.map(|base| format!("{}\\{name}", base.trim_end_matches(['\\', '/'])))
    };
    // Cover the WitCode install directory name.
    let name = "WitCode";
    push_candidate(join_app(env.get_trimmed("ProgramFiles"), name));
    push_candidate(join_app(env.get_trimmed("ProgramFiles(x86)"), name));
    push_candidate(join_app(env.get_trimmed("ProgramW6432"), name));
    push_candidate(join_app(
        env.get_trimmed("LOCALAPPDATA")
            .map(|base| format!("{base}\\Programs")),
        name,
    ));
    let mut seen = std::collections::BTreeSet::new();
    for forbidden in candidates {
        if let Some(normalized) = windows_comparable_path(&forbidden) {
            if !seen.insert(normalized) {
                continue;
            }
        }
        if is_windows_path_equal_or_inside(&target, &forbidden) {
            return Err(StorageError::ForbiddenDataBaseDir {
                target: target_base_dir.to_path_buf(),
                forbidden_dir: PathBuf::from(forbidden),
            });
        }
    }
    Ok(())
}

/// Validate against the current process environment/platform.
pub fn validate_data_base_dir_target(target_base_dir: &Path) -> Result<()> {
    let env = WitcodeEnv::from_process();
    validate_data_base_dir_target_with(target_base_dir, current_platform_node_name(), &env, None)
}

/// `getCliStorageRoot(storageRoot)`: if basename is `cli`, use as-is, else append `cli`.
pub fn cli_storage_root_for(storage_root: &Path) -> PathBuf {
    if storage_root.file_name().and_then(|v| v.to_str()) == Some("cli") {
        storage_root.to_path_buf()
    } else {
        storage_root.join("cli")
    }
}

/// Compute the data root for migration backups, mirroring upstream rules.
pub fn backup_dir_for_tasks_database(db_path: &Path) -> PathBuf {
    let directory = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let data_root = if directory.file_name().and_then(|v| v.to_str()) == Some("v2") {
        directory.parent().unwrap_or(directory)
    } else {
        directory
    };
    data_root.join("backup")
}

pub fn backup_dir_for_cli_database(db_path: &Path) -> PathBuf {
    let directory = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let is_cli_db = directory.file_name().and_then(|v| v.to_str()) == Some("db")
        && directory
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|v| v.to_str())
            == Some("cli");
    let data_root = if is_cli_db {
        directory
            .parent()
            .and_then(|p| p.parent())
            .unwrap_or(directory)
    } else {
        directory
    };
    data_root.join("backup")
}

/// Node `path.win32.isAbsolute` / POSIX absolute check for env validation.
pub fn is_absolute_user_path(value: &str) -> bool {
    if cfg!(windows) {
        let bytes = value.as_bytes();
        if value.starts_with('\\') || value.starts_with('/') {
            return true;
        }
        bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
    } else {
        Path::new(value).is_absolute()
    }
}

/// Resolve `~` / `~/...` against a home directory; otherwise make absolute lexically.
pub fn resolve_user_path(value: &str, home: &Path) -> PathBuf {
    if value == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        return home.join(rest);
    }
    let path = Path::new(value);
    if path.is_absolute() {
        normalize_lexical(path)
    } else {
        let base = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        normalize_lexical(&base.join(path))
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Node `path.resolve`-style lexical absolute path (no symlink resolution, no `~` expansion).
pub fn resolve_lexical_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize_lexical(path)
    } else {
        let base = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        normalize_lexical(&base.join(path))
    }
}

/// Result of resolving `WITCODE_CREDENTIALS_FILE`.
pub fn read_assigned_credentials_file(env: &WitcodeEnv) -> Result<Option<PathBuf>> {
    let Some(value) = env.get_trimmed(WITCODE_CREDENTIALS_FILE_ENV) else {
        return Ok(None);
    };
    if !is_absolute_user_path(&value) {
        return Err(StorageError::InvalidCredentialsFileEnv { value });
    }
    Ok(Some(PathBuf::from(value)))
}

/// Path resolver mirroring `packages/services/src/paths.ts`,
/// `packages/services/src/setting/settingService.ts`, CLI bootstrap paths and
/// `apps/witcode-cli/packages/adapters/src/storage/session-store/paths.ts`.
#[derive(Debug, Clone)]
pub struct WitcodePaths {
    env: WitcodeEnv,
    system_home: PathBuf,
    default_base_dir: PathBuf,
    env_base_dir: Option<PathBuf>,
    base_override: Option<PathBuf>,
}

impl WitcodePaths {
    /// Build from the current process environment (captures env/default base once,
    /// like upstream module-level `envDataBaseDir` / `defaultDataBaseDir`).
    pub fn from_env() -> Result<Self> {
        let env = WitcodeEnv::from_process();
        let system_home = system_home_dir()?;
        Ok(Self::from_parts(env, system_home))
    }

    /// Build from an explicit environment map (no fallback to real process env).
    pub fn from_env_map(env: WitcodeEnv) -> Result<Self> {
        let system_home = env_home(&env).ok_or(StorageError::HomeDirUnavailable)?;
        Ok(Self::from_parts(env, system_home))
    }

    pub fn from_env_map_with_system_home(env: WitcodeEnv, system_home: PathBuf) -> Self {
        Self::from_parts(env, system_home)
    }

    /// Injectable root directory (no reliance on the real user's home unless `~` is resolved).
    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        let base = base_dir.into();
        Self {
            env: WitcodeEnv::default(),
            system_home: base.clone(),
            default_base_dir: base.clone(),
            env_base_dir: None,
            base_override: Some(base),
        }
    }

    /// Explicit base dir plus env snapshot for tests / hosted usage.
    pub fn with_env_and_base(env: WitcodeEnv, base_dir: impl Into<PathBuf>) -> Self {
        let base = base_dir.into();
        Self {
            env,
            system_home: base.clone(),
            default_base_dir: base.clone(),
            env_base_dir: None,
            base_override: Some(base),
        }
    }

    fn from_parts(env: WitcodeEnv, system_home: PathBuf) -> Self {
        // Upstream: process.env.HOME?.trim() || homedir()
        let default_base_dir = env
            .get_trimmed("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| system_home.clone());
        let env_base_dir = env
            .get_trimmed(WITCODE_DATA_BASE_DIR_ENV)
            .map(PathBuf::from);
        Self {
            env,
            system_home,
            default_base_dir,
            env_base_dir,
            base_override: None,
        }
    }

    pub fn env(&self) -> &WitcodeEnv {
        &self.env
    }

    /// `setDataBaseDir(dir)`: `None`/blank clears the in-memory override.
    pub fn set_data_base_dir(&mut self, dir: Option<&str>) {
        self.base_override = dir
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
    }

    /// Priority: setDataBaseDir() > WITCODE_DATA_BASE_DIR > HOME/homedir.
    pub fn data_base_dir(&self) -> &Path {
        if let Some(base) = &self.base_override {
            base
        } else if let Some(base) = &self.env_base_dir {
            base
        } else {
            &self.default_base_dir
        }
    }

    /// `{base}/.witcode`
    pub fn data_root_dir(&self) -> PathBuf {
        self.data_base_dir().join(DATA_ROOT_DIR_NAME)
    }

    /// `{base}/.witcode/v2`
    pub fn app_config_dir(&self) -> PathBuf {
        self.data_root_dir().join("v2")
    }

    /// `{base}/.witcode/workspace/default`
    pub fn conversation_workspace_dir(&self) -> PathBuf {
        self.data_root_dir().join("workspace").join("default")
    }

    /// `{appConfigDir}/setting.json`
    pub fn setting_file(&self) -> PathBuf {
        self.app_config_dir().join("setting.json")
    }

    /// `{base}/.witcode/backup` (default migration backup directory)
    pub fn backup_dir(&self) -> PathBuf {
        self.data_root_dir().join("backup")
    }

    /// Home used by settingService bootstrap: WITCODE_DESKTOP_HOME_DIR > HOME > USERPROFILE > homedir.
    pub fn bootstrap_home_dir(&self) -> PathBuf {
        self.env
            .get_trimmed(WITCODE_DESKTOP_HOME_DIR_ENV)
            .or_else(|| self.env.get_trimmed("HOME"))
            .or_else(|| self.env.get_trimmed("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| self.system_home.clone())
    }

    /// `{home}/.witcode/v2/setting.json` — the bootstrap settings pointer (stores dataBaseDir).
    pub fn bootstrap_setting_file(&self) -> PathBuf {
        self.bootstrap_home_dir()
            .join(DATA_ROOT_DIR_NAME)
            .join("v2")
            .join("setting.json")
    }

    /// Home used by CLI / Agent instructions. Upstream comment: only HOME/USERPROFILE;
    /// ignores WITCODE_DATA_BASE_DIR and WITCODE_DESKTOP_HOME_DIR.
    pub fn agent_user_instructions_home_dir(&self) -> PathBuf {
        self.env
            .get_trimmed("HOME")
            .or_else(|| self.env.get_trimmed("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| self.system_home.clone())
    }

    /// `{home}/.witcode/AGENTS.md`
    pub fn agent_user_instructions_file(&self) -> PathBuf {
        self.agent_user_instructions_home_dir()
            .join(DATA_ROOT_DIR_NAME)
            .join("AGENTS.md")
    }

    /// Assigned credentials file from WITCODE_CREDENTIALS_FILE (if set).
    pub fn assigned_credentials_file(&self) -> Result<Option<PathBuf>> {
        read_assigned_credentials_file(&self.env)
    }

    /// `getCredentialsFilePath()`: WITCODE_CREDENTIALS_FILE (absolute) or `{appConfigDir}/credentials.json`.
    pub fn credentials_file(&self) -> Result<PathBuf> {
        if let Some(assigned) = self.assigned_credentials_file()? {
            return Ok(assigned);
        }
        Ok(self.app_config_dir().join("credentials.json"))
    }

    /// Sidecar file `credential-source` next to a credentials file.
    pub fn credential_source_file_for(credentials_file: &Path) -> PathBuf {
        credentials_file.with_file_name("credential-source")
    }

    /// Sidecar file `credential-secret` next to a credentials file.
    pub fn credential_secret_file_for(credentials_file: &Path) -> PathBuf {
        credentials_file.with_file_name("credential-secret")
    }

    /// `${credentialsFile}.recovery-generation`
    pub fn credential_recovery_generation_file_for(credentials_file: &Path) -> PathBuf {
        let mut name = credentials_file.as_os_str().to_os_string();
        name.push(".recovery-generation");
        PathBuf::from(name)
    }

    /// `${credentialsFile}.keyring` lock target.
    pub fn credential_keyring_lock_file_for(credentials_file: &Path) -> PathBuf {
        let mut name = credentials_file.as_os_str().to_os_string();
        name.push(".keyring.lock");
        PathBuf::from(name)
    }

    /// `{appConfigDir}/provider_config.json`
    pub fn provider_config_file(&self) -> PathBuf {
        self.app_config_dir().join("provider_config.json")
    }

    /// `{appConfigDir}/runtime/provider`
    pub fn runtime_provider_dir(&self) -> PathBuf {
        self.app_config_dir().join("runtime").join("provider")
    }

    /// `{appConfigDir}/sessions/{workspaceHash}/{taskId}.json`
    pub fn legacy_task_session_snapshot_path(
        &self,
        workspace_path: &str,
        task_id: &str,
        workspace_identity: Option<&str>,
    ) -> PathBuf {
        self.app_config_dir()
            .join("sessions")
            .join(workspace_hash(workspace_path, workspace_identity))
            .join(format!("{task_id}.json"))
    }

    /// `{appConfigDir}/sessions/{workspaceHash}/{taskId}.deleted.json`
    pub fn legacy_deleted_task_session_snapshot_path(
        &self,
        workspace_path: &str,
        task_id: &str,
        workspace_identity: Option<&str>,
    ) -> PathBuf {
        self.app_config_dir()
            .join("sessions")
            .join(workspace_hash(workspace_path, workspace_identity))
            .join(format!("{task_id}.deleted.json"))
    }

    /// `{appConfigDir}/tasks-index.sqlite`
    pub fn tasks_index_db_path(&self) -> PathBuf {
        self.app_config_dir().join(TASKS_INDEX_FILE)
    }

    pub fn tasks_index_wal_path(&self) -> PathBuf {
        PathBuf::from(format!("{}-wal", self.tasks_index_db_path().display()))
    }

    pub fn tasks_index_shm_path(&self) -> PathBuf {
        PathBuf::from(format!("{}-shm", self.tasks_index_db_path().display()))
    }

    pub fn tasks_index_journal_path(&self) -> PathBuf {
        PathBuf::from(format!("{}-journal", self.tasks_index_db_path().display()))
    }

    /// `{base}/.witcode/cli` (provider workspace config dir; WITCODE_AGENT_RUNTIME.nativeConfigDir).
    pub fn provider_workspace_config_dir(&self) -> PathBuf {
        self.data_root_dir().join("cli")
    }

    /// CLI storage root: `{dataRoot}/cli` (or `{dataRoot}` itself if already named `cli`).
    pub fn cli_storage_root(&self) -> PathBuf {
        cli_storage_root_for(&self.data_root_dir())
    }

    /// `{cli}/config.json`
    pub fn cli_config_file(&self) -> PathBuf {
        self.cli_storage_root().join("config.json")
    }

    pub fn cli_db_dir(&self) -> PathBuf {
        self.cli_storage_root().join("db")
    }

    /// `{cli}/db/db.sqlite`
    pub fn cli_db_file(&self) -> PathBuf {
        self.cli_db_dir().join("db.sqlite")
    }

    pub fn cli_memories_dir(&self) -> PathBuf {
        self.cli_storage_root().join("memories")
    }

    pub fn cli_workflows_dir(&self) -> PathBuf {
        self.cli_storage_root().join("workflows")
    }

    /// User-level workflow directory (`~/.witcode/workflows`) referenced by CLI workflow resolvers.
    pub fn user_workflows_dir(&self) -> PathBuf {
        self.agent_user_instructions_home_dir()
            .join(DATA_ROOT_DIR_NAME)
            .join("workflows")
    }

    /// Subagent output root (`{cli}/agents`) for output.txt / metadata.json.
    pub fn cli_agents_dir(&self) -> PathBuf {
        self.cli_storage_root().join("agents")
    }

    /// Plugin storage root (`{cli}/plugins`).
    pub fn cli_plugins_dir(&self) -> PathBuf {
        self.cli_storage_root().join("plugins")
    }

    /// Model IO directory: `{cli}/debug` in development, `{cli}/rollout` otherwise.
    pub fn cli_model_io_dir(&self, is_development: bool) -> PathBuf {
        self.cli_storage_root()
            .join(if is_development { "debug" } else { "rollout" })
    }

    /// OS homedir snapshot used by `getDefaultSessionDbPath()`.
    pub fn os_home_dir(&self) -> PathBuf {
        platform_os_home(&self.env, &self.system_home)
    }

    /// `getDefaultSessionDbPath()`: `{homedir}/.witcode/cli/db/db.sqlite` (ignores WITCODE_DATA_BASE_DIR).
    pub fn default_session_db_path(&self) -> PathBuf {
        self.os_home_dir()
            .join(DATA_ROOT_DIR_NAME)
            .join("cli")
            .join("db")
            .join("db.sqlite")
    }

    /// Session DB path from env overrides: WITCODE_SESSION_DB_PATH then WITCODE_SESSION_DB.
    pub fn session_db_path_env_override(&self) -> Option<PathBuf> {
        let value = self
            .env
            .get_trimmed(WITCODE_SESSION_DB_PATH_ENV)
            .or_else(|| self.env.get_trimmed(WITCODE_SESSION_DB_ENV))?;
        Some(resolve_user_path(&value, &self.os_home_dir()))
    }

    /// Session DB path resolution: env override > configured `storage.sessionDbPath` > default.
    pub fn session_db_path_with_config(&self, configured: Option<&str>) -> PathBuf {
        if let Some(env_path) = self.session_db_path_env_override() {
            return env_path;
        }
        if let Some(configured) = configured.map(str::trim).filter(|v| !v.is_empty()) {
            return resolve_user_path(configured, &self.os_home_dir());
        }
        self.default_session_db_path()
    }

    /// Session DB path without a loaded CLI config file.
    pub fn session_db_path(&self) -> PathBuf {
        self.session_db_path_with_config(None)
    }

    /// Resolve a `~/...` path against the OS homedir snapshot.
    pub fn resolve_user_path(&self, value: &str) -> PathBuf {
        resolve_user_path(value, &self.os_home_dir())
    }

    /// `{appConfigDir}/agents-state.json`
    pub fn agents_state_file(&self) -> PathBuf {
        self.app_config_dir().join("agents-state.json")
    }

    /// `{appConfigDir}/extensions/grants.json`
    pub fn extensions_grants_file(&self) -> PathBuf {
        self.app_config_dir().join("extensions").join("grants.json")
    }

    /// `{appConfigDir}/extensions/audit`
    pub fn extensions_audit_dir(&self) -> PathBuf {
        self.app_config_dir().join("extensions").join("audit")
    }

    /// `{appConfigDir}/telemetry-state.json`
    pub fn telemetry_state_file(&self) -> PathBuf {
        self.app_config_dir().join("telemetry-state.json")
    }

    /// `${telemetryStateFile}.lock` lock target.
    pub fn telemetry_state_lock_file(&self) -> PathBuf {
        let mut name = self.telemetry_state_file().into_os_string();
        name.push(".lock");
        PathBuf::from(name)
    }

    /// `{appConfigDir}/onboarding-record.json`
    pub fn onboarding_record_file(&self) -> PathBuf {
        self.app_config_dir().join("onboarding-record.json")
    }

    /// `{appConfigDir}/bot-config.v3.json`
    pub fn bot_config_v3_file(&self) -> PathBuf {
        self.app_config_dir().join("bot-config.v3.json")
    }

    /// `{appConfigDir}/bot-state.v3.json`
    pub fn bot_state_v3_file(&self) -> PathBuf {
        self.app_config_dir().join("bot-state.v3.json")
    }

    /// `{appConfigDir}/bots-model-cache.v2.json`
    pub fn bots_model_cache_v2_file(&self) -> PathBuf {
        self.app_config_dir().join("bots-model-cache.v2.json")
    }

    /// `{appConfigDir}/bots-runtime-locks`
    pub fn bots_runtime_locks_dir(&self) -> PathBuf {
        self.app_config_dir().join("bots-runtime-locks")
    }

    /// `{dataRoot}/feedback`
    pub fn feedback_root_dir(&self) -> PathBuf {
        self.data_root_dir().join("feedback")
    }

    pub fn feedback_attachment_dir(&self) -> PathBuf {
        self.feedback_root_dir().join("attachments")
    }

    pub fn feedback_log_archive_dir(&self) -> PathBuf {
        self.feedback_root_dir().join("logs")
    }

    /// `{dataRoot}/export-log-stage`
    pub fn export_log_stage_dir(&self) -> PathBuf {
        self.data_root_dir().join("export-log-stage")
    }

    /// `{dataRoot}/export-log`
    pub fn export_log_dir(&self) -> PathBuf {
        self.data_root_dir().join("export-log")
    }

    /// `{dataRoot}/git-checkpoint-index`
    pub fn git_checkpoint_index_root_dir(&self) -> PathBuf {
        self.data_root_dir().join("git-checkpoint-index")
    }

    /// Workspace-level key: trimmed workspaceIdentity if non-empty, else workspacePath.
    pub fn workspace_key<'a>(
        &self,
        workspace_path: &'a str,
        workspace_identity: Option<&'a str>,
    ) -> &'a str {
        workspace_identity
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(workspace_path)
    }
}

/// SHA-256 first 12 hex chars of workspace key (orchestrator session snapshots).
pub fn workspace_hash(workspace_path: &str, workspace_identity: Option<&str>) -> String {
    let key = workspace_identity
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(workspace_path);
    let digest = Sha256::digest(key.as_bytes());
    let hex = crate::hex::encode(&digest);
    hex[..12].to_string()
}

/// Normalize a workspace path for identity construction (remote identity helpers).
pub fn normalize_workspace_path_for_identity(workspace_path: &str) -> String {
    let replaced = workspace_path.replace('\\', "/");
    let mut collapsed = String::with_capacity(replaced.len() + 1);
    let mut prev_slash = false;
    for ch in replaced.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    let trimmed = collapsed.trim_matches('/');
    format!("/{trimmed}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_normalization_basics() {
        assert_eq!(
            normalize_win32("C:\\Program Files\\WitCode\\"),
            "c:\\program files\\witcode"
        );
        assert!(is_windows_path_equal_or_inside(
            "C:\\Program Files\\WitCode\\sub",
            "C:\\Program Files\\WitCode"
        ));
        assert!(!is_windows_path_equal_or_inside(
            "C:\\Program Files\\WitCode2",
            "C:\\Program Files\\WitCode"
        ));
        assert!(is_windows_path_equal_or_inside(
            "C:\\Users\\a\\AppData\\Local\\Programs\\WitCode",
            "C:\\Users\\a\\AppData\\Local\\Programs\\WitCode"
        ));
    }

    #[test]
    fn normalize_identity_path() {
        assert_eq!(
            normalize_workspace_path_for_identity("C:\\work\\\\a\\"),
            "/C:/work/a"
        );
        assert_eq!(normalize_workspace_path_for_identity("/"), "/");
    }
}
