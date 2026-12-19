use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::error::{IoStage, PreinstalledError};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_temp_suffix() -> String {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}", std::process::id(), counter)
}

fn is_temp_file_name(name: &str) -> bool {
    name.starts_with('.') && (name.contains(".tmp-") || name.contains(".tmp."))
}

fn is_retryable_rename_error(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied
        || matches!(error.raw_os_error(), Some(5) | Some(32) | Some(33))
}

/// Writes bytes to path atomically: temp file in the same directory, fsync, then rename with a
/// short retry loop for transient Windows sharing violations.
pub(crate) fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), PreinstalledError> {
    let parent = path
        .parent()
        .ok_or_else(|| PreinstalledError::storage("path has no parent directory"))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| PreinstalledError::storage("path has no valid file name"))?;
    fs::create_dir_all(parent)
        .map_err(|error| PreinstalledError::from_io(IoStage::Storage, &error))?;
    let tmp_path = parent.join(format!(".{file_name}.tmp-{}", next_temp_suffix()));
    let write_result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(PreinstalledError::from_io(IoStage::Storage, &error));
    }

    let mut last_error: Option<io::Error> = None;
    for attempt in 0..8u32 {
        match fs::rename(&tmp_path, path) {
            Ok(()) => return Ok(()),
            Err(error) if is_retryable_rename_error(&error) && attempt < 7 => {
                last_error = Some(error);
                thread::sleep(Duration::from_millis(10 * u64::from(attempt + 1)));
            }
            Err(error) => {
                last_error = Some(error);
                break;
            }
        }
    }
    let _ = fs::remove_file(&tmp_path);
    let error = last_error.unwrap_or_else(|| io::Error::other("atomic rename failed"));
    Err(PreinstalledError::from_io(IoStage::Storage, &error))
}

pub(crate) fn write_json_atomic<T: Serialize>(
    path: &Path,
    value: &T,
) -> Result<(), PreinstalledError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|_| PreinstalledError::storage("serialize json"))?;
    write_bytes_atomic(path, &bytes)
}

/// Reads a JSON file. Missing files return Ok(None); invalid JSON returns a storage error.
pub(crate) fn read_json_file<T: DeserializeOwned>(
    path: &Path,
) -> Result<Option<T>, PreinstalledError> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| PreinstalledError::storage("invalid json")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(PreinstalledError::from_io(IoStage::Storage, &error)),
    }
}

/// Best-effort removal of leftover atomic temp files in one directory.
pub(crate) fn cleanup_stale_temp_files(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if is_temp_file_name(name) && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Removes a directory tree with a small retry loop for transient Windows sharing violations.
pub(crate) fn remove_dir_all_retry(path: &Path) -> Result<(), PreinstalledError> {
    if !path.exists() {
        return Ok(());
    }
    let mut last_error: Option<io::Error> = None;
    for attempt in 0..4u32 {
        match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) if is_retryable_rename_error(&error) && attempt < 3 => {
                last_error = Some(error);
                thread::sleep(Duration::from_millis(20 * u64::from(attempt + 1)));
            }
            Err(error) => {
                last_error = Some(error);
                break;
            }
        }
    }
    let error = last_error.unwrap_or_else(|| io::Error::other("remove directory failed"));
    Err(PreinstalledError::from_io(IoStage::Storage, &error))
}
