use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{Result, StorageError};

pub const DEFAULT_LOCK_RETRY_DELAYS_MS: [u64; 5] = [25, 50, 100, 200, 400];
pub const DEFAULT_LOCK_OWNERLESS_GRACE_MS: u64 = 100;
pub const DEFAULT_LOCK_MAX_WAIT_MS: u64 = 8_000;
pub const DEFAULT_RENAME_RETRY_DELAYS_MS: [u64; 7] = [50, 100, 200, 400, 800, 1_600, 3_200];
pub const DEFAULT_PRIVATE_RENAME_RETRY_DELAYS_MS: [u64; 5] = [50, 100, 200, 400, 800];
pub const DEFAULT_TEMP_FILE_STALE_MS: u64 = 60_000;
const MAX_LOCK_METADATA_CLOCK_SKEW_MS: u64 = 5 * 60_000;

#[derive(Debug, Clone)]
pub struct FileLockOptions {
    pub retry_delays_ms: Vec<u64>,
    pub ownerless_grace_ms: u64,
    pub max_wait_ms: u64,
}

impl Default for FileLockOptions {
    fn default() -> Self {
        Self {
            retry_delays_ms: DEFAULT_LOCK_RETRY_DELAYS_MS.to_vec(),
            ownerless_grace_ms: DEFAULT_LOCK_OWNERLESS_GRACE_MS,
            max_wait_ms: DEFAULT_LOCK_MAX_WAIT_MS,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AtomicWriteOptions {
    pub rename_retry_delays_ms: Vec<u64>,
    pub lock: FileLockOptions,
    pub temp_file_stale_ms: u64,
    pub use_file_lock: bool,
}

impl Default for AtomicWriteOptions {
    fn default() -> Self {
        Self {
            rename_retry_delays_ms: DEFAULT_RENAME_RETRY_DELAYS_MS.to_vec(),
            lock: FileLockOptions::default(),
            temp_file_stale_ms: DEFAULT_TEMP_FILE_STALE_MS,
            use_file_lock: true,
        }
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn sleep_ms(ms: u64) {
    if ms > 0 {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

fn process_lock_for(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    map.entry(path.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn lock_path_for(file_path: &Path) -> PathBuf {
    let mut name = file_path.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

/// Guard for the upstream-compatible directory lock (`<filePath>.lock/owner-*.json`).
pub struct FileLockGuard {
    lock_dir: PathBuf,
    owner_file: PathBuf,
    released: bool,
}

impl FileLockGuard {
    fn new(lock_dir: PathBuf, owner_file: PathBuf) -> Self {
        Self {
            lock_dir,
            owner_file,
            released: false,
        }
    }

    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let _ = fs::remove_file(&self.owner_file);
        let _ = fs::remove_dir(&self.lock_dir);
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

#[derive(Debug, Default)]
struct OwnerMetadata {
    created_at: Option<u64>,
    pid: Option<u32>,
}

fn parse_owner_json(raw: &str, observed_at: u64) -> OwnerMetadata {
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return OwnerMetadata::default();
    };
    let created_at = value
        .get("createdAt")
        .and_then(Value::as_f64)
        .and_then(|v| {
            if v.is_finite()
                && v >= 0.0
                && (v as u64) <= observed_at + MAX_LOCK_METADATA_CLOCK_SKEW_MS
            {
                Some(v as u64)
            } else {
                None
            }
        });
    let pid = value.get("pid").and_then(Value::as_u64).and_then(|v| {
        if v > 0 && v <= 9_007_199_254_740_991 && v <= u32::MAX as u64 {
            Some(v as u32)
        } else {
            None
        }
    });
    OwnerMetadata { created_at, pid }
}

fn metadata_mtime_ms(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn valid_timestamp(value: u64, observed_at: u64) -> Option<u64> {
    if value <= observed_at + MAX_LOCK_METADATA_CLOCK_SKEW_MS {
        Some(value)
    } else {
        None
    }
}

fn is_owner_reclaimable(owner_file: &Path, ownerless_grace_ms: u64) -> bool {
    let observed_at = now_millis();
    let raw = match fs::read_to_string(owner_file) {
        Ok(raw) => raw,
        Err(_) => return false,
    };
    let metadata = parse_owner_json(&raw, observed_at);
    let created_at = match metadata.created_at {
        Some(created) => created,
        None => match fs::metadata(owner_file) {
            Ok(stat) => {
                valid_timestamp(metadata_mtime_ms(&stat), observed_at).unwrap_or(observed_at)
            }
            Err(_) => return false,
        },
    };
    let owner_exited = metadata.pid.map(|pid| !process_alive(pid)).unwrap_or(false);
    let ownerless_stale =
        metadata.pid.is_none() && observed_at.saturating_sub(created_at) >= ownerless_grace_ms;
    owner_exited || ownerless_stale
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            // ERROR_INVALID_PARAMETER (87) means no such process; access denied means alive.
            return err != 87;
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code);
        CloseHandle(handle);
        if ok == 0 {
            return true;
        }
        // STILL_ACTIVE = 259
        exit_code == 259
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    if pid > i32::MAX as u32 {
        return false;
    }
    let result = unsafe { kill(pid as i32, 0) };
    if result == 0 {
        true
    } else {
        // ESRCH = 3 on Linux/macOS; any other error (e.g. EPERM) means the process exists.
        std::io::Error::last_os_error().raw_os_error() != Some(3)
    }
}

#[cfg(not(any(windows, unix)))]
fn process_alive(_pid: u32) -> bool {
    true
}

fn remove_abandoned_lock(lock_path: &Path, ownerless_grace_ms: u64) -> bool {
    let Ok(stat) = fs::symlink_metadata(lock_path) else {
        return false;
    };
    if stat.is_dir() {
        let Ok(entries) = fs::read_dir(lock_path) else {
            return false;
        };
        let entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();
        let owners: Vec<_> = entries
            .iter()
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with("owner-") && name.ends_with(".json")
            })
            .map(|entry| entry.path())
            .collect();
        if owners.len() == 1 {
            let owner_file = &owners[0];
            if !is_owner_reclaimable(owner_file, ownerless_grace_ms) {
                return false;
            }
            let _ = fs::remove_file(owner_file);
            if fs::remove_dir(lock_path).is_ok() {
                return true;
            }
            return false;
        }
        let observed_at = now_millis();
        let dir_ts = valid_timestamp(metadata_mtime_ms(&stat), observed_at).unwrap_or(observed_at);
        if observed_at.saturating_sub(dir_ts) < ownerless_grace_ms {
            return false;
        }
        for owner in &owners {
            if !is_owner_reclaimable(owner, ownerless_grace_ms) {
                return false;
            }
        }
        for entry in &entries {
            let _ = fs::remove_file(entry.path());
        }
        return fs::remove_dir(lock_path).is_ok();
    }

    // Legacy single-file lock from older versions.
    let Ok(raw) = fs::read_to_string(lock_path) else {
        return false;
    };
    if !is_owner_reclaimable(lock_path, ownerless_grace_ms) {
        return false;
    }
    match fs::read_to_string(lock_path) {
        Ok(again) if again == raw => fs::remove_file(lock_path).is_ok(),
        _ => false,
    }
}

fn is_windows_lock_path_busy_error(error: &std::io::Error) -> bool {
    if !cfg!(windows) {
        return false;
    }
    matches!(error.kind(), std::io::ErrorKind::PermissionDenied)
}

fn lock_timeout_error(file_path: &Path, lock_path: &Path, waited_ms: u64) -> StorageError {
    StorageError::LockTimeout {
        file_path: file_path.to_path_buf(),
        lock_path: lock_path.to_path_buf(),
        waited_ms,
    }
}

/// Acquire the same on-disk lock shape as upstream `acquireFileLock`.
pub fn acquire_file_lock(file_path: &Path, options: &FileLockOptions) -> Result<FileLockGuard> {
    let lock_dir = lock_path_for(file_path);
    let token = format!(
        "{}-{}-{}",
        std::process::id(),
        now_millis(),
        uuid::Uuid::new_v4().simple()
    );
    let owner_file = lock_dir.join(format!("owner-{token}.json"));
    let payload = format!(
        "{{\"pid\":{},\"createdAt\":{},\"token\":\"{token}\"}}\n",
        std::process::id(),
        now_millis()
    );
    let started_at = now_millis();
    let effective_grace = options.ownerless_grace_ms.min(options.max_wait_ms / 2);

    let parent = file_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);
    if let Some(parent) = parent {
        fs::create_dir_all(&parent).map_err(|e| StorageError::io(&parent, e))?;
    } else {
        fs::create_dir_all(".").map_err(|e| StorageError::io(".", e))?;
    }

    let mut attempt: usize = 0;
    let last_removal_error: Option<std::io::Error> = None;
    loop {
        let mut created_lock = false;
        let mut result_error: Option<std::io::Error> = None;
        match fs::create_dir(&lock_dir) {
            Ok(()) => {
                created_lock = true;
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&owner_file)
                {
                    Ok(mut file) => {
                        if let Err(e) = file.write_all(payload.as_bytes()) {
                            result_error = Some(e);
                        }
                        drop(file);
                    }
                    Err(e) => result_error = Some(e),
                }
                if result_error.is_none() {
                    let mut owners: Vec<String> = Vec::new();
                    match fs::read_dir(&lock_dir) {
                        Ok(entries) => {
                            for entry in entries.flatten() {
                                let name = entry.file_name().to_string_lossy().into_owned();
                                if name.starts_with("owner-") && name.ends_with(".json") {
                                    owners.push(name);
                                }
                            }
                        }
                        Err(e) => result_error = Some(e),
                    }
                    let expected = format!("owner-{token}.json");
                    if result_error.is_none() && (owners.len() != 1 || owners[0] != expected) {
                        result_error = Some(std::io::Error::new(
                            std::io::ErrorKind::AlreadyExists,
                            "WitCode file lock ownership changed during acquire",
                        ));
                    }
                }
                if result_error.is_none() {
                    return Ok(FileLockGuard::new(lock_dir, owner_file));
                }
            }
            Err(e) => result_error = Some(e),
        }

        if created_lock {
            let _ = fs::remove_file(&owner_file);
            let _ = fs::remove_dir(&lock_dir);
        }
        let Some(error) = result_error else {
            // unreachable: invited loop only after an error
            continue;
        };
        let error_code = error.raw_os_error();
        let lost_created_lock =
            created_lock && (error.kind() == std::io::ErrorKind::NotFound || error_code == Some(2));
        let already_exists = error.kind() == std::io::ErrorKind::AlreadyExists
            || error_code == Some(17)
            || error_code == Some(183);
        let busy_on_windows = !created_lock && is_windows_lock_path_busy_error(&error);
        if !already_exists && !lost_created_lock && !busy_on_windows {
            return Err(StorageError::io(&lock_dir, error));
        }

        let elapsed = now_millis().saturating_sub(started_at);
        if elapsed >= options.max_wait_ms {
            if busy_on_windows {
                return Err(StorageError::io(&lock_dir, error));
            }
            if let Some(removal) = &last_removal_error {
                if matches!(removal.kind(), std::io::ErrorKind::PermissionDenied) {
                    return Err(StorageError::io(
                        &lock_dir,
                        std::io::Error::new(removal.kind(), removal.to_string()),
                    ));
                }
            }
            return Err(lock_timeout_error(file_path, &lock_dir, elapsed));
        }

        if remove_abandoned_lock(&lock_dir, effective_grace) {
            continue;
        }

        let remaining = options.max_wait_ms.saturating_sub(elapsed);
        if options.retry_delays_ms.is_empty() || remaining == 0 {
            if busy_on_windows {
                return Err(StorageError::io(&lock_dir, error));
            }
            if let Some(removal) = &last_removal_error {
                if matches!(removal.kind(), std::io::ErrorKind::PermissionDenied) {
                    return Err(StorageError::io(
                        &lock_dir,
                        std::io::Error::new(removal.kind(), removal.to_string()),
                    ));
                }
            }
            return Err(lock_timeout_error(file_path, &lock_dir, elapsed));
        }
        let delay = options
            .retry_delays_ms
            .get(attempt.min(options.retry_delays_ms.len() - 1))
            .copied()
            .unwrap_or(remaining);
        sleep_ms(delay.min(remaining));
        attempt += 1;
    }
}

/// Process-FIFO + cross-process locked execution (mirrors upstream `withFileLock`).
pub fn with_file_lock<T, F>(file_path: &Path, task: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    with_file_lock_options(file_path, &FileLockOptions::default(), task)
}

pub fn with_file_lock_options<T, F>(
    file_path: &Path,
    options: &FileLockOptions,
    task: F,
) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    let process_lock = process_lock_for(file_path);
    let _process_guard = process_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _guard = acquire_file_lock(file_path, options)?;
    task()
}

fn is_retryable_rename_error(error: &std::io::Error) -> bool {
    if matches!(error.kind(), std::io::ErrorKind::PermissionDenied) {
        return true;
    }
    matches!(
        error.raw_os_error(),
        Some(1) | Some(5) | Some(13) | Some(16) | Some(32) | Some(33)
    )
}

fn rename_with_retry(temp: &Path, target: &Path, delays: &[u64]) -> std::io::Result<()> {
    let mut attempt: usize = 0;
    loop {
        match fs::rename(temp, target) {
            Ok(()) => return Ok(()),
            Err(error) => {
                let Some(delay) = delays.get(attempt).copied() else {
                    return Err(error);
                };
                if !is_retryable_rename_error(&error) {
                    return Err(error);
                }
                sleep_ms(delay);
                attempt += 1;
            }
        }
    }
}

fn random_token() -> String {
    let mut bytes = [0u8; 8];
    let _ = getrandom::fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn cleanup_stale_temp_files_for_target(target: &Path, exclude: &Path, stale_ms: u64) {
    let Some(dir) = target.parent() else {
        return;
    };
    let Some(name) = target.file_name().and_then(|v| v.to_str()) else {
        return;
    };
    let prefix = format!("{name}.");
    let now = now_millis();
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        if !file_name.starts_with(&prefix) || !file_name.ends_with(".tmp") {
            continue;
        }
        let temp_path = entry.path();
        if temp_path == exclude {
            continue;
        }
        if let Ok(metadata) = fs::metadata(&temp_path) {
            let mtime = metadata_mtime_ms(&metadata);
            if now.saturating_sub(mtime) < stale_ms {
                continue;
            }
            let _ = fs::remove_file(&temp_path);
        }
    }
}

/// Atomic temp + rename JSON/text write, mirroring upstream `atomicWriteText`.
pub fn atomic_write_text(
    file_path: &Path,
    content: &str,
    options: &AtomicWriteOptions,
) -> Result<()> {
    let parent = file_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| StorageError::io(parent, e))?;
    let base = file_path
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("file");
    let temp_file = parent.join(format!(
        "{base}.{}.{}.{}.tmp",
        std::process::id(),
        now_millis(),
        random_token()
    ));

    let _lock_guard = if options.use_file_lock {
        Some(acquire_file_lock(file_path, &options.lock)?)
    } else {
        None
    };

    let write_result = (|| -> Result<()> {
        cleanup_stale_temp_files_for_target(file_path, &temp_file, options.temp_file_stale_ms);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_file)
            .map_err(|e| StorageError::io(&temp_file, e))?;
        file.write_all(content.as_bytes())
            .map_err(|e| StorageError::io(&temp_file, e))?;
        file.flush().map_err(|e| StorageError::io(&temp_file, e))?;
        drop(file);
        rename_with_retry(&temp_file, file_path, &options.rename_retry_delays_ms)
            .map_err(|e| StorageError::io(file_path, e))
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&temp_file);
    }
    write_result
}

pub fn atomic_write_json<T: Serialize>(
    file_path: &Path,
    value: &T,
    options: &AtomicWriteOptions,
) -> Result<()> {
    let content = serde_json::to_string_pretty(value)
        .map_err(|e| StorageError::json(file_path, e.to_string()))?;
    atomic_write_text(file_path, &content, options)
}

pub fn atomic_write_json_newline<T: Serialize>(
    file_path: &Path,
    value: &T,
    options: &AtomicWriteOptions,
) -> Result<()> {
    let mut content = serde_json::to_string_pretty(value)
        .map_err(|e| StorageError::json(file_path, e.to_string()))?;
    content.push('\n');
    atomic_write_text(file_path, &content, options)
}

/// Read a JSON object config file for update. Missing file -> empty object; corrupt/non-object errors.
pub fn read_json_object_file_for_update(
    file_path: &Path,
) -> Result<serde_json::Map<String, Value>> {
    let raw = match fs::read_to_string(file_path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(serde_json::Map::new());
        }
        Err(_error) => {
            return Err(StorageError::JsonObjectFileUnreadable {
                path: file_path.to_path_buf(),
                message: format!("Failed to read config file {}", file_path.display()),
            });
        }
    };
    let parsed: Value =
        serde_json::from_str(&raw).map_err(|_| StorageError::JsonObjectFileUnreadable {
            path: file_path.to_path_buf(),
            message: format!("Config file {} is not valid JSON", file_path.display()),
        })?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err(StorageError::JsonObjectFileUnreadable {
            path: file_path.to_path_buf(),
            message: format!(
                "Config file {} must contain a JSON object",
                file_path.display()
            ),
        }),
    }
}

/// Read → update → atomic replace with trailing newline (upstream `updateJsonObjectFile`).
pub fn update_json_object_file<F>(file_path: &Path, update: F) -> Result<()>
where
    F: FnOnce(serde_json::Map<String, Value>) -> serde_json::Map<String, Value>,
{
    let current = read_json_object_file_for_update(file_path)?;
    let next = update(current);
    let mut content = serde_json::to_string_pretty(&Value::Object(next))
        .map_err(|e| StorageError::json(file_path, e.to_string()))?;
    content.push('\n');
    atomic_write_private_text_file(file_path, &content)
}

#[cfg(unix)]
fn write_private_exclusive(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(content)?;
    file.flush()
}

#[cfg(not(unix))]
fn write_private_exclusive(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(content)?;
    file.flush()
}

/// Private (0600 on POSIX) atomic write matching upstream `atomicWritePrivateTextFile`.
pub fn atomic_write_private_text_file(file_path: &Path, content: &str) -> Result<()> {
    let parent = file_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| StorageError::io(parent, e))?;
    let base = file_path
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("file");
    let temp_path = parent.join(format!(
        ".{base}.{}.{}.{}.tmp",
        std::process::id(),
        now_millis(),
        random_token()
    ));
    let result = (|| -> Result<()> {
        write_private_exclusive(&temp_path, content.as_bytes())
            .map_err(|e| StorageError::io(&temp_path, e))?;
        rename_with_retry(
            &temp_path,
            file_path,
            &DEFAULT_PRIVATE_RENAME_RETRY_DELAYS_MS,
        )
        .map_err(|e| StorageError::io(file_path, e))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

fn appended_path(file_path: &Path, suffix: &str) -> PathBuf {
    let mut name = file_path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Back up a corrupt file to `<file>.corrupt-<sha256[:24]>.bak` idempotently.
pub fn backup_corrupt_file(file_path: &Path) -> Result<PathBuf> {
    let content = fs::read(file_path).map_err(|e| StorageError::io(file_path, e))?;
    let digest = Sha256::digest(&content);
    let digest_hex = crate::hex::encode(&digest);
    let content_id = &digest_hex[..24];
    let backup_path = appended_path(file_path, &format!(".corrupt-{content_id}.bak"));
    match write_private_exclusive(&backup_path, &content) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(StorageError::io(&backup_path, error)),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&backup_path, fs::Permissions::from_mode(0o600));
    }
    Ok(backup_path)
}

/// Atomically read-modify-write helper under the file lock.
pub fn update_json_object_file_locked<F>(file_path: &Path, update: F) -> Result<()>
where
    F: FnOnce(serde_json::Map<String, Value>) -> Result<serde_json::Map<String, Value>>,
{
    with_file_lock(file_path, || {
        let current = read_json_object_file_for_update(file_path)?;
        let next = update(current)?;
        let mut content = serde_json::to_string_pretty(&Value::Object(next))
            .map_err(|e| StorageError::json(file_path, e.to_string()))?;
        content.push('\n');
        atomic_write_text(
            file_path,
            &content,
            &AtomicWriteOptions {
                use_file_lock: false,
                ..AtomicWriteOptions::default()
            },
        )
    })
}

/// Append one compact JSON line (JSONL) under the file lock.
pub fn append_jsonl_line<T: Serialize>(file_path: &Path, value: &T) -> Result<()> {
    let mut line =
        serde_json::to_string(value).map_err(|e| StorageError::json(file_path, e.to_string()))?;
    line.push('\n');
    with_file_lock(file_path, || {
        let parent = file_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|e| StorageError::io(parent, e))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(file_path)
            .map_err(|e| StorageError::io(file_path, e))?;
        file.write_all(line.as_bytes())
            .map_err(|e| StorageError::io(file_path, e))?;
        file.flush().map_err(|e| StorageError::io(file_path, e))
    })
}

/// Read a JSONL file into values; missing file yields an empty vector.
pub fn read_jsonl<T: serde::de::DeserializeOwned>(file_path: &Path) -> Result<Vec<T>> {
    let raw = match fs::read_to_string(file_path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(StorageError::io(file_path, error)),
    };
    let mut values = Vec::new();
    for (index, line) in raw.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value = serde_json::from_str(line).map_err(|e| StorageError::Json {
            path: file_path.to_path_buf(),
            message: format!("line {}: {e}", index + 1),
        })?;
        values.push(value);
    }
    Ok(values)
}

/// Read a whole file as bytes (helper to keep IO errors normalized).
pub fn read_file_bytes(file_path: &Path) -> Result<Vec<u8>> {
    let mut file = File::open(file_path).map_err(|e| StorageError::io(file_path, e))?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer)
        .map_err(|e| StorageError::io(file_path, e))?;
    Ok(buffer)
}
