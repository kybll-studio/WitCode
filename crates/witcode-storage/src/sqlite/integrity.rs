use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{DatabaseStartupErrorCode, Result, StorageError};
use crate::paths::{TASKS_INDEX_FILE, TASKS_INDEX_SIDECARS};

const MAX_INTEGRITY_ERRORS: usize = 64;

/// Explicit non-unique secondary indexes that can be safely rebuilt with REINDEX.
pub const REBUILDABLE_INDEXES: &[(&str, &str)] = &[
    ("idx_automation_runs_by_automation", "automation_runs"),
    ("idx_automations_due", "automations"),
    ("idx_automations_retry", "automations"),
    ("idx_automations_target_task", "automations"),
    ("idx_automations_workspace", "automations"),
    ("idx_off_peak_pick", "off_peak_tasks"),
    ("idx_off_peak_ws", "off_peak_tasks"),
    ("idx_task_group_members_group_order", "task_group_members"),
    (
        "idx_task_group_view_node_orders_order",
        "task_group_view_node_orders",
    ),
    ("idx_tasks_cron_automation", "tasks"),
    ("idx_tasks_host_worktree", "tasks"),
    ("idx_tasks_off_peak_task", "tasks"),
    ("idx_tasks_project", "tasks"),
    ("idx_tasks_workspace_archived_updated", "tasks"),
    ("idx_tasks_workspace_pinned_updated", "tasks"),
];

pub const TASKS_INDEX_GROUP_NAMES: [&str; 4] = [
    TASKS_INDEX_FILE,
    "tasks-index.sqlite-wal",
    "tasks-index.sqlite-shm",
    "tasks-index.sqlite-journal",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryFile {
    pub identity: String,
    pub digest: String,
}

/// Tuple shape compatible with upstream `recoveryGroupSchema`:
/// `[main, wal|null, shm|null, journal|null]`.
pub type RecoveryGroup = [Option<RecoveryFile>; 4];

#[derive(Debug, Clone)]
pub struct FileStat {
    pub identity: String,
    pub fingerprint: String,
    pub nlink: u64,
    pub is_file: bool,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub volume_key: u64,
}

fn corrupt(message: impl Into<String>) -> StorageError {
    StorageError::CorruptStorage(message.into())
}

fn integrity_diagnostics(conn: &Connection) -> Result<Vec<String>> {
    let mut statement = conn
        .prepare(&format!(
            "PRAGMA main.integrity_check({MAX_INTEGRITY_ERRORS})"
        ))
        .map_err(StorageError::Sqlite)?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(StorageError::Sqlite)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StorageError::Sqlite)?;
    Ok(rows)
}

fn parse_index_diagnostic(diagnostic: &str) -> Option<(bool, String)> {
    if let Some(rest) = diagnostic.strip_prefix("row ") {
        let digits_end = rest.find(|c: char| !c.is_ascii_digit())?;
        if digits_end == 0 {
            return None;
        }
        let (_, tail) = rest.split_at(digits_end);
        let index_name = tail.strip_prefix(" missing from index ")?;
        if !is_valid_index_name(index_name) {
            return None;
        }
        return Some((false, index_name.to_string()));
    }
    if let Some(index_name) = diagnostic.strip_prefix("wrong # of entries in index ") {
        if !is_valid_index_name(index_name) {
            return None;
        }
        return Some((true, index_name.to_string()));
    }
    None
}

fn is_valid_index_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn verify_foreign_keys(conn: &Connection) -> Result<()> {
    let violation: Option<i64> = conn
        .query_row("PRAGMA main.foreign_key_check", [], |row| row.get(0))
        .optional()
        .map_err(StorageError::Sqlite)?;
    if violation.is_some() {
        return Err(corrupt(
            "Task storage contains inconsistent table references",
        ));
    }
    Ok(())
}

fn lookup_rebuildable(name: &str) -> Option<&'static str> {
    REBUILDABLE_INDEXES
        .iter()
        .find(|(index, _)| *index == name)
        .map(|(_, table)| *table)
}

fn index_is_explicit_non_unique(conn: &Connection, table: &str, name: &str) -> Result<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM pragma_index_list(?, 'main') AS i \
             JOIN main.sqlite_schema AS s ON s.name = i.name AND s.tbl_name = ? \
             WHERE i.name = ? AND i.origin = 'c' AND i.\"unique\" = 0 \
               AND s.type = 'index' AND s.sql IS NOT NULL AND s.rootpage > 1",
            rusqlite::params![table, table, name],
            |row| row.get(0),
        )
        .optional()
        .map_err(StorageError::Sqlite)?;
    Ok(found.is_some())
}

/// Port of `checkTasksIndexIntegrity`. Caller must hold a write transaction.
pub fn check_tasks_index_integrity(conn: &Connection) -> Result<Vec<String>> {
    let page_count: i64 = conn
        .query_row("PRAGMA main.page_count", [], |row| row.get(0))
        .map_err(StorageError::Sqlite)?;
    if page_count == 0 {
        return Err(corrupt(
            "Task storage integrity check cannot verify an empty database",
        ));
    }
    let diagnostics = integrity_diagnostics(conn)?;
    if diagnostics.len() == 1 && diagnostics[0] == "ok" {
        return Ok(Vec::new());
    }
    if diagnostics.is_empty() || diagnostics.len() >= MAX_INTEGRITY_ERRORS {
        return Err(corrupt("Task storage integrity diagnostics are incomplete"));
    }
    let mut indexes: Vec<String> = Vec::new();
    let mut wrong_counts: Vec<String> = Vec::new();
    for diagnostic in &diagnostics {
        let Some((wrong_count, name)) = parse_index_diagnostic(diagnostic) else {
            return Err(corrupt(
                "Task storage has damage outside known secondary index entries",
            ));
        };
        if lookup_rebuildable(&name).is_none() {
            return Err(corrupt(
                "Task storage has damage outside known secondary index entries",
            ));
        }
        if wrong_count {
            if !wrong_counts.contains(&name) {
                wrong_counts.push(name);
            }
        } else if !indexes.contains(&name) {
            indexes.push(name);
        }
    }
    if indexes.is_empty() || wrong_counts.iter().any(|name| !indexes.contains(name)) {
        return Err(corrupt(
            "Task storage index counts do not establish missing entries",
        ));
    }
    for name in &indexes {
        let Some(table) = lookup_rebuildable(name) else {
            return Err(corrupt(
                "Task storage index is not an explicit non-unique index on its known table",
            ));
        };
        if !index_is_explicit_non_unique(conn, table, name)? {
            return Err(corrupt(
                "Task storage index is not an explicit non-unique index on its known table",
            ));
        }
    }
    verify_foreign_keys(conn)?;
    let before: i64 = conn
        .query_row("SELECT total_changes()", [], |row| row.get(0))
        .map_err(StorageError::Sqlite)?;
    for name in &indexes {
        conn.execute_batch(&format!("REINDEX main.\"{name}\""))
            .map_err(StorageError::Sqlite)?;
    }
    let after: i64 = conn
        .query_row("SELECT total_changes()", [], |row| row.get(0))
        .map_err(StorageError::Sqlite)?;
    if after != before {
        return Err(corrupt("Task storage repair changed authoritative records"));
    }
    let verified = integrity_diagnostics(conn)?;
    if verified.len() != 1 || verified[0] != "ok" {
        return Err(corrupt(
            "Task storage index repair failed its integrity recheck",
        ));
    }
    verify_foreign_keys(conn)?;
    Ok(indexes)
}

/// Port of `verifyTasksIndexStorageIntegrity` (BEGIN IMMEDIATE + integrity check/repair + COMMIT).
pub fn verify_tasks_index_storage_integrity(
    path: &Path,
    busy_timeout_ms: Option<u64>,
) -> Result<Vec<String>> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| {
        wrap_startup_error(
            path,
            None,
            StorageError::MigrationFailed {
                db_path: path.to_path_buf(),
                kind: DatabaseStartupErrorCode::from_rusqlite(&e),
                migration_id: None,
                message: e.to_string(),
            },
        )
    })?;
    let busy = busy_timeout_ms.unwrap_or(25);
    conn.busy_timeout(Duration::from_millis(busy))
        .map_err(StorageError::Sqlite)?;
    conn.execute_batch("PRAGMA trusted_schema = OFF")
        .map_err(StorageError::Sqlite)?;
    conn.execute_batch("BEGIN IMMEDIATE").map_err(|e| {
        let kind = DatabaseStartupErrorCode::from_rusqlite(&e);
        StorageError::MigrationFailed {
            db_path: path.to_path_buf(),
            kind,
            migration_id: None,
            message: e.to_string(),
        }
    })?;
    let result = check_tasks_index_integrity(&conn);
    let finalize = match result {
        Ok(repaired) => match conn.execute_batch("COMMIT") {
            Ok(()) => Ok(repaired),
            Err(e) => Err(StorageError::Sqlite(e)),
        },
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    };
    let _ = conn.close();
    finalize
}

fn wrap_startup_error(
    _path: &Path,
    _migration_id: Option<&str>,
    error: StorageError,
) -> StorageError {
    error
}

pub fn inspect_lstat(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(StorageError::io(path, error)),
    }
}

pub fn inspect_file(path: &Path) -> Result<Option<fs::Metadata>> {
    let file = inspect_lstat(path)?;
    if let Some(meta) = &file {
        if !meta.is_file() {
            return Err(corrupt(format!(
                "Not a regular migration file: {}",
                path.display()
            )));
        }
    }
    Ok(file)
}

#[cfg(windows)]
pub fn file_stat(path: &Path, meta: &fs::Metadata) -> FileStat {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let creation_ns = meta.creation_time().saturating_mul(100);
    let write_ns = meta.last_write_time().saturating_mul(100);
    let mut volume: u32 = 0;
    let mut index: u64 = 0;
    let mut nlink: u32 = 1;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if !wide.contains(&0) {
        wide.push(0);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE && !handle.is_null() {
            let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
            if unsafe { GetFileInformationByHandle(handle, &mut info) } != 0 {
                volume = info.dwVolumeSerialNumber;
                index = ((info.nFileIndexHigh as u64) << 32) | u64::from(info.nFileIndexLow);
                nlink = info.nNumberOfLinks;
            }
            unsafe { CloseHandle(handle) };
        }
    }
    FileStat {
        identity: format!("{volume}:{index}:{creation_ns}"),
        fingerprint: format!("{}:{}", meta.file_size(), write_ns),
        nlink: u64::from(nlink),
        is_file: meta.is_file(),
        is_dir: meta.is_dir(),
        is_symlink: meta.file_type().is_symlink(),
        volume_key: u64::from(volume),
    }
}

#[cfg(unix)]
pub fn file_stat(_path: &Path, meta: &fs::Metadata) -> FileStat {
    use std::os::unix::fs::MetadataExt;
    let ctime_ns = meta
        .ctime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.ctime_nsec());
    let mtime_ns = meta
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec());
    FileStat {
        identity: format!("{}:{}:{}", meta.dev(), meta.ino(), ctime_ns),
        fingerprint: format!("{}:{}", meta.size(), mtime_ns),
        nlink: meta.nlink(),
        is_file: meta.is_file(),
        is_dir: meta.is_dir(),
        is_symlink: meta.file_type().is_symlink(),
        volume_key: meta.dev(),
    }
}

#[cfg(not(any(windows, unix)))]
pub fn file_stat(_path: &Path, meta: &fs::Metadata) -> FileStat {
    FileStat {
        identity: "0:0:0".to_string(),
        fingerprint: format!("{}:0", meta.len()),
        nlink: 1,
        is_file: meta.is_file(),
        is_dir: meta.is_dir(),
        is_symlink: meta.file_type().is_symlink(),
        volume_key: 0,
    }
}

pub fn stat_stamp(stat: Option<&FileStat>) -> Option<String> {
    stat.map(|stat| format!("{}:{}:{}", stat.identity, stat.fingerprint, stat.nlink))
}

pub fn check_tasks_index_sidecars(main: &Path) -> Result<bool> {
    let mut present = false;
    for suffix in TASKS_INDEX_SIDECARS {
        let mut name = main.as_os_str().to_os_string();
        name.push(suffix);
        if inspect_file(&PathBuf::from(name))?.is_some() {
            present = true;
        }
    }
    Ok(present)
}

/// Port of `verifyTaskDatabase`: read-only integrity check + initialized page count.
/// Returns the main database identity when verification succeeds, `None` if it does not exist.
pub fn verify_task_database(path: &Path, preserve_target_sidecars: bool) -> Result<Option<String>> {
    let file = inspect_file(path)?;
    let mut sidecars = Vec::new();
    for suffix in TASKS_INDEX_SIDECARS {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        sidecars.push(inspect_file(&PathBuf::from(name))?);
    }
    let (wal, shm, journal) = (&sidecars[0], &sidecars[1], &sidecars[2]);
    let Some(file_meta) = file else {
        if wal.is_some() || shm.is_some() || journal.is_some() {
            return Err(corrupt(format!(
                "Task database sidecar has no main file: {}",
                path.display()
            )));
        }
        return Ok(None);
    };
    if preserve_target_sidecars && wal.is_some() && shm.is_none() {
        return Err(corrupt("Cannot verify target WAL without its SHM"));
    }
    // Read-only SQLite may still create a SHM file when WAL is enabled. When there is no WAL
    // or rollback journal, open the file as immutable so verification never creates sidecars.
    let immutable = preserve_target_sidecars && wal.is_none() && journal.is_none();
    let conn = if immutable {
        let uri = sqlite_file_uri(path, "?mode=ro&immutable=1");
        Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
    } else {
        Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
    }
    .map_err(|e| {
        StorageError::CorruptStorage(format!(
            "SQLite integrity check failed: {} ({e})",
            path.display()
        ))
    })?;
    let verification = (|| -> rusqlite::Result<(Vec<String>, i64)> {
        let rows = {
            let mut statement = conn.prepare("PRAGMA integrity_check(1)")?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
        Ok((rows, page_count))
    })();
    let (rows, page_count) = verification.map_err(|error| {
        corrupt(format!(
            "SQLite integrity check failed: {} ({error})",
            path.display()
        ))
    })?;
    if rows.len() != 1 || rows[0] != "ok" {
        return Err(corrupt(format!(
            "SQLite integrity check failed: {}",
            path.display()
        )));
    }
    if page_count == 0 {
        return Err(corrupt(format!(
            "Task database has not been initialized: {}",
            path.display()
        )));
    }
    let stat = file_stat(path, &file_meta);
    Ok(Some(stat.identity))
}

fn sqlite_file_uri(path: &Path, query: &str) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(raw.len() + 8);
    for byte in raw.bytes() {
        let keep =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/' | b':');
        if keep {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push_str(&format!("{byte:02X}"));
        }
    }
    if encoded.starts_with('/') {
        format!("file://{encoded}{query}")
    } else {
        format!("file:///{encoded}{query}")
    }
}

/// Native SQLite corruption detection: primary result code 11 (CORRUPT) or 26 (NOTADB).
pub fn is_native_tasks_storage_corruption(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(err, _) => {
            matches!(
                err.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            ) || matches!(err.extended_code & 0xff, 11 | 26)
        }
        _ => false,
    }
}

fn prove_recovery_file(path: &Path, stat: &FileStat) -> Result<RecoveryFile> {
    let mut file = File::open(path).map_err(|e| StorageError::io(path, e))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| StorageError::io(path, e))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = crate::hex::encode(&hasher.finalize());
    let after = inspect_file(path)?.ok_or_else(|| {
        corrupt(format!(
            "Task database recovery file changed during verification: {}",
            path.display()
        ))
    })?;
    if stat_stamp(Some(&file_stat(path, &after))) != stat_stamp(Some(stat)) {
        return Err(corrupt(format!(
            "Task database recovery file changed during verification: {}",
            path.display()
        )));
    }
    Ok(RecoveryFile {
        identity: stat.identity.clone(),
        digest,
    })
}

fn group_paths(target_root: &Path) -> [PathBuf; 4] {
    TASKS_INDEX_GROUP_NAMES
        .iter()
        .map(|name| target_root.join(name))
        .collect::<Vec<_>>()
        .try_into()
        .expect("4 group names")
}

fn read_group_existing(target_root: &Path) -> Result<[Option<FileStat>; 4]> {
    let mut result: [Option<FileStat>; 4] = [None, None, None, None];
    for (index, path) in group_paths(target_root).iter().enumerate() {
        if let Some(meta) = inspect_file(path)? {
            result[index] = Some(file_stat(path, &meta));
        }
    }
    Ok(result)
}

/// Port of `reconcileRecoveryGroup`: verify and archive the whole SQLite file group
/// (main + WAL/SHM/journal) using hard links.
pub fn reconcile_recovery_group(
    target_root: &Path,
    dir: &Path,
    files: &RecoveryGroup,
    archived_only: bool,
) -> Result<()> {
    let target_meta = inspect_lstat(target_root)?;
    if !archived_only {
        match fs::create_dir(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(StorageError::io(dir, error)),
        }
    }
    let recovery_meta = inspect_lstat(dir)?;
    let target_stat = target_meta
        .as_ref()
        .map(|meta| file_stat(target_root, meta));
    let recovery_stat = recovery_meta.as_ref().map(|meta| file_stat(dir, meta));
    let Some(target_stat) = target_stat.filter(|stat| stat.is_dir) else {
        return Err(corrupt(
            "Cannot establish the same-volume recovery directory",
        ));
    };
    let Some(recovery_stat) = recovery_stat.filter(|stat| stat.is_dir) else {
        return Err(corrupt(
            "Cannot establish the same-volume recovery directory",
        ));
    };
    if target_stat.volume_key != recovery_stat.volume_key {
        return Err(corrupt(
            "Cannot establish the same-volume recovery directory",
        ));
    }

    let names = TASKS_INDEX_GROUP_NAMES;
    let inspect_pair = |name: &str,
                        expected: Option<&RecoveryFile>,
                        verify_digest: bool|
     -> Result<(Option<FileStat>, Option<FileStat>)> {
        let from = target_root.join(name);
        let to = dir.join(name);
        let original_meta = if archived_only {
            None
        } else {
            inspect_file(&from)?
        };
        let archived_meta = inspect_file(&to)?;
        let original = original_meta.as_ref().map(|meta| file_stat(&from, meta));
        let archived = archived_meta.as_ref().map(|meta| file_stat(&to, meta));
        let file = original.as_ref().or(archived.as_ref());
        let aliases = if original.is_some() && archived.is_some() {
            2u64
        } else {
            1u64
        };
        if expected.is_some() != file.is_some() {
            return Err(corrupt(format!(
                "Unexpected task database recovery file: {name}"
            )));
        }
        if let (Some(expected), Some(file_stat)) = (expected, file) {
            for entry in [original.as_ref(), archived.as_ref()].into_iter().flatten() {
                if entry.nlink != aliases || entry.identity != expected.identity {
                    return Err(corrupt(format!(
                        "Cannot establish recovery ownership: {name}"
                    )));
                }
            }
            if verify_digest {
                let prove_path = if original.is_some() { from } else { to };
                let proven = prove_recovery_file(&prove_path, file_stat)?;
                if proven.identity != expected.identity || proven.digest != expected.digest {
                    return Err(corrupt(format!(
                        "Cannot establish recovery ownership: {name}"
                    )));
                }
            }
        }
        Ok((original, archived))
    };

    let mut verified = Vec::with_capacity(4);
    for (index, name) in names.iter().enumerate() {
        verified.push(inspect_pair(name, files[index].as_ref(), true)?);
    }
    if archived_only {
        return Ok(());
    }
    for (index, name) in names.iter().enumerate() {
        let expected = files[index].as_ref();
        let from = target_root.join(name);
        let to = dir.join(name);
        let (original, archived) = inspect_pair(name, expected, false)?;
        let checked = &verified[index];
        if stat_stamp(original.as_ref()) != stat_stamp(checked.0.as_ref())
            || stat_stamp(archived.as_ref()) != stat_stamp(checked.1.as_ref())
        {
            return Err(corrupt(format!(
                "Recovery directory or database file changed: {name}"
            )));
        }
        let Some(current_recovery) = inspect_lstat(dir)?.map(|m| file_stat(dir, &m)) else {
            return Err(corrupt(
                "Recovery directory or database file changed: ".to_string() + name,
            ));
        };
        if current_recovery.identity != recovery_stat.identity {
            return Err(corrupt(format!(
                "Recovery directory or database file changed: {name}"
            )));
        }
        let Some(original_stat) = original else {
            continue;
        };
        if archived.is_none() {
            fs::hard_link(&from, &to).map_err(|e| StorageError::io(&to, e))?;
        }
        let (linked_original, linked_archived) = inspect_pair(name, expected, false)?;
        let (Some(linked_original), Some(_linked_archived)) = (linked_original, linked_archived)
        else {
            return Err(corrupt(format!(
                "Database file changed during recovery: {name}"
            )));
        };
        if linked_original.fingerprint != original_stat.fingerprint {
            return Err(corrupt(format!(
                "Database file changed during recovery: {name}"
            )));
        }
        fs::remove_file(&from).map_err(|e| StorageError::io(&from, e))?;
    }
    if read_group_existing(target_root)?
        .iter()
        .any(Option::is_some)
    {
        return Err(corrupt("New task database files appeared during recovery"));
    }
    Ok(())
}

/// Prove the current target database group and return its recovery tuple.
pub fn prove_recovery_group(target_root: &Path) -> Result<RecoveryGroup> {
    let before = read_group_existing(target_root)?;
    let after_meta = read_group_existing(target_root)?;
    if before.iter().zip(after_meta.iter()).any(|(a, b)| {
        stat_stamp(a.as_ref()) != stat_stamp(b.as_ref())
            || b.as_ref().map(|s| s.nlink != 1).unwrap_or(false)
    }) {
        return Err(corrupt(
            "Target task database group changed during SQLite verification",
        ));
    }
    let paths = group_paths(target_root);
    let mut group: RecoveryGroup = [None, None, None, None];
    for index in 0..4 {
        if let Some(stat) = &before[index] {
            group[index] = Some(prove_recovery_file(&paths[index], stat)?);
        }
    }
    if group[0].is_none() {
        return Err(corrupt(
            "Target task database disappeared during verification",
        ));
    }
    Ok(group)
}

/// `verifyMigrationTarget` subset for pre-copy verification of an existing target database.
pub fn verify_migration_target_database(target_root: &Path) -> Result<Option<String>> {
    let before = read_group_existing(target_root)?;
    let target_path = target_root.join(TASKS_INDEX_FILE);
    let database = verify_task_database(&target_path, true)?;
    if let Some(expected) = &before[0] {
        let current = read_group_existing(target_root)?;
        if stat_stamp(current[0].as_ref()) != stat_stamp(Some(expected)) {
            return Err(corrupt("Target task database changed during verification"));
        }
        if database.is_some() && database.as_deref() != Some(expected.identity.as_str()) {
            return Err(corrupt("Target task database changed during verification"));
        }
    }
    Ok(database)
}
